use super::generated::Access;
use super::{JavaProjectSnapshot, JavaSemanticState};
use crate::{
    Project, ProjectPath, WorktreeId, java_runtime::JDTLS, lsp_store::java::class_title,
    navigation::Root, project_settings::ProjectSettings,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, ToPointUtf16, point_to_lsp};
use lsp::{LanguageServer, LanguageServerId, Uri};
use settings::Settings as _;
use std::{
    collections::BTreeMap,
    ops::Range,
    path::Path,
    sync::{Arc, Weak},
};
use text::Anchor;
use util::rel_path::RelPath;
use worktree::WorktreeSettings;

fn visible_source(project: &Project, access: &Access, path: &ProjectPath, cx: &App) -> bool {
    let settings = WorktreeSettings::get(Some(path.into()), cx);
    !settings.is_path_private(&path.path)
        && !settings.is_path_excluded(&path.path)
        && project
            .absolute_path(path, cx)
            .is_some_and(|absolute| access.allows(&absolute))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaUsageKind {
    References,
    Implementations,
}

#[derive(serde::Deserialize, serde::Serialize, Debug)]
struct WireLocation {
    uri: String,
    range: lsp::Range,
}

// JDT returns Location[] for both operations. Preserve raw URIs for validation
// before the generic URL parser can normalize network paths and dot segments.
struct Implementations;
impl lsp::request::Request for Implementations {
    type Params = lsp::GotoDefinitionParams;
    type Result = Option<Vec<WireLocation>>;
    const METHOD: &'static str = lsp::request::GotoImplementation::METHOD;
}

struct References;
impl lsp::request::Request for References {
    type Params = lsp::ReferenceParams;
    type Result = Option<Vec<WireLocation>>;
    const METHOD: &'static str = lsp::request::References::METHOD;
}

#[derive(Clone)]
pub struct JavaSymbol {
    spelling: String,
    source: Entity<Buffer>,
    anchor: Anchor,
    tree: WorktreeId,
    uri: Uri,
    server: Weak<LanguageServer>,
    server_id: LanguageServerId,
}

/// A hierarchy is expanded across multiple requests, sometimes after a full
/// project reimport. Pin the original inputs even when the spelling survives.
#[derive(Clone)]
pub struct JavaHierarchyQuery {
    symbol: JavaSymbol,
    revision: Arc<UsageRevision>,
    root: Root,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UsageRevision {
    tree: WorktreeId,
    server: LanguageServerId,
    anchor: Anchor,
    document: clock::Global,
    semantics: JavaSemanticState,
    sources: u64,
}

impl UsageRevision {
    fn capture(project: &Project, query: &JavaSymbol, cx: &App) -> Result<Self> {
        let semantics = project.java_semantic_state(query.tree, Some(query.server_id));
        ensure!(
            matches!(
                semantics,
                JavaSemanticState::Ready(_) | JavaSemanticState::Untracked
            ),
            "Wait for Java project synchronization"
        );
        Ok(Self {
            tree: query.tree,
            server: query.server_id,
            anchor: query.anchor,
            document: query.source.read(cx).version(),
            semantics,
            sources: project.java_source_revision(query.tree),
        })
    }

    fn validate(&self, project: &Project, query: &JavaSymbol, cx: &mut App) -> Result<()> {
        query.current_server(project, cx)?;
        ensure!(
            *self == Self::capture(project, query, cx)?,
            "Java source or project changed during search"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaUsageScope {
    Production,
    Test,
    Unknown,
    Library,
}

/// UTF-8 byte range within the excerpt, independent of the original UTF-16 column.
pub type JavaUsageSnippet = (String, Range<usize>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JavaUsage {
    pub module: Option<String>,
    pub scope: JavaUsageScope,
    pub generated: bool,
    pub source_set: Option<String>,
    pub label: String,
    pub range: lsp::Range,
    uri: Uri,
    path: Option<ProjectPath>,
    revision: Arc<UsageRevision>,
}

#[derive(Default)]
pub struct JavaUsages {
    pub project: Vec<JavaUsage>,
    pub libraries: Vec<JavaUsage>,
    pub omitted: usize,
    partial: bool,
}

impl Project {
    pub fn java_hierarchy_query(
        &self,
        buffer: Entity<Buffer>,
        anchor: Anchor,
        cx: &mut App,
    ) -> Result<JavaHierarchyQuery> {
        let symbol = self.java_symbol(buffer, anchor, cx)?;
        let root = Root::capture(self, symbol.tree, cx).context("Java project is unavailable")?;
        let revision = Arc::new(UsageRevision::capture(self, &symbol, cx)?);
        let query = JavaHierarchyQuery {
            symbol,
            root,
            revision,
        };
        ensure!(
            query.visible(self, query.symbol.uri(), cx),
            "Java hierarchy source is unavailable"
        );
        Ok(query)
    }

    pub fn java_symbol(
        &self,
        source: Entity<Buffer>,
        anchor: Anchor,
        cx: &mut App,
    ) -> Result<JavaSymbol> {
        let buffer = source.read(cx);
        ensure!(
            buffer
                .language()
                .is_some_and(|language| language.name() == "Java"),
            "Expected Java source"
        );
        let store = self.lsp_store();
        let store = store.read(cx);
        // Locally rendered signatures do not use the line numbers of the
        // server's virtual source document.
        ensure!(
            store.compiled_java_selection(&source, None).is_none(),
            "{}",
            i18n::t("Find usages of a compiled declaration from a source reference.")
        );
        let (server_id, uri, tree) = if let Some(origin) = store.java_class_origin(&source) {
            origin
        } else {
            let path = buffer
                .file()
                .and_then(|file| file.as_local())
                .context("Missing local source")?
                .abs_path(cx);
            let (worktree, relative) = self
                .find_worktree(&path, cx)
                .context("Missing Java worktree")?;
            ensure!(
                !worktree
                    .read(cx)
                    .entry_for_path(&relative)
                    .is_some_and(|entry| entry.is_external),
                "External Java source"
            );
            let mut servers = store
                .relevant_server_ids_for_capability_check(&source, cx)
                .into_iter()
                .filter(|id| {
                    store
                        .language_server_for_id(*id)
                        .is_some_and(|server| server.name() == JDTLS)
                });
            let id = servers.next().context("JDT LS is not ready")?;
            ensure!(servers.next().is_none(), "Ambiguous JDT LS instances");
            (
                id,
                Uri::from_file_path(path)
                    .ok()
                    .context("Invalid Java source path")?,
                worktree.read(cx).id(),
            )
        };
        ensure!(
            self.is_local() && !self.is_shared(),
            "Java usage search requires a local project"
        );
        ensure!(
            anchor.is_valid(buffer.as_text_snapshot()),
            "The source symbol has changed"
        );
        // A surviving anchor can end up inside a different identifier. This guard
        // invalidates the label and selection. Only JDT resolves the actual symbol.
        let snapshot = buffer.snapshot();
        let (word, _) = snapshot.surrounding_word(anchor, None);
        let spelling = snapshot.text_for_range(word).collect();
        let server = self
            .lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(server_id, tree, cx))?;
        Ok(JavaSymbol {
            spelling,
            source,
            anchor,
            tree,
            uri,
            server: Arc::downgrade(&server),
            server_id,
        })
    }

    pub fn java_usages(
        &self,
        query: &JavaSymbol,
        kind: JavaUsageKind,
        cx: &mut Context<Self>,
    ) -> Task<Result<JavaUsages>> {
        let query = query.clone();
        let server = query.current_server(self, cx);
        let revision = match UsageRevision::capture(self, &query, cx) {
            Ok(revision) => Arc::new(revision),
            Err(error) => return Task::ready(Err(error)),
        };
        let tree = self
            .worktree_for_id(query.tree, cx)
            .map(|tree| tree.read(cx).snapshot());
        let model = self
            .java_projects_for_worktree(query.tree)
            .find(|(id, _)| *id == query.server_id)
            .and_then(|(_, state)| state.snapshot())
            .cloned();
        let timeout = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .get_request_timeout();
        let document = query.source.read(cx).text_snapshot();
        cx.spawn(async move |project, cx| {
            let tree = tree.context("Java worktree closed")?;
            let server = server?;
            let params = lsp::ReferenceParams {
                text_document_position: lsp::TextDocumentPositionParams {
                    text_document: lsp::TextDocumentIdentifier {
                        uri: query.uri.clone(),
                    },
                    position: point_to_lsp(query.anchor.to_point_utf16(&document)),
                },
                context: lsp::ReferenceContext {
                    include_declaration: false,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let references = match kind {
                JavaUsageKind::References => server
                    .request::<References>(params, timeout)
                    .await
                    .into_response()?
                    .unwrap_or_default(),
                JavaUsageKind::Implementations => {
                    let request = lsp::GotoDefinitionParams {
                        text_document_position_params: params.text_document_position,
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    };
                    server
                        .request::<Implementations>(request, timeout)
                        .await
                        .into_response()?
                        .unwrap_or_default()
                }
            };
            // A JAR may contribute thousands of results. Keep positions opaque until
            // navigation instead of eagerly opening every class and source file.
            let calculation = revision.clone();
            let mut usages = cx
                .background_spawn(async move {
                    JavaUsages::collect(references, &tree, model.as_deref(), calculation)
                })
                .await;
            project.update(cx, |project, cx| {
                revision.validate(project, &query, cx)?;
                let access =
                    Access::new(project, query.tree, cx).context("Missing Java worktree")?;
                let mut last = None;
                let count = usages.project.len();
                usages.project.retain(|usage| {
                    let Some(path) = &usage.path else {
                        return false;
                    };
                    // Usages are sorted by module and file. Check settings once per file.
                    if let Some((previous, visible)) = &last
                        && path == previous
                    {
                        return *visible;
                    }
                    let visible = visible_source(project, &access, path, cx);
                    last = Some((path.clone(), visible));
                    visible
                });
                usages.omitted += count - usages.project.len();
                Ok(usages)
            })?
        })
    }

    /// Resolve just the visible page. Reading a preview must not register thousands
    /// of additional documents with JDT or create buffers in the editor.
    pub fn java_usage_snippets(
        &self,
        query: &JavaSymbol,
        targets: Vec<JavaUsage>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<Option<JavaUsageSnippet>>>> {
        let Some(first) = targets.first() else {
            return Task::ready(Ok(Vec::new()));
        };
        let revision = first.revision.clone();
        let inputs = (|| {
            ensure!(targets.len() <= 32, "Too many Java usage previews");
            revision.validate(self, query, cx)?;
            let access = Access::new(self, query.tree, cx).context("Missing Java worktree")?;
            let mut files = BTreeMap::new();
            for (index, target) in targets.iter().enumerate() {
                ensure!(
                    Arc::ptr_eq(&target.revision, &revision),
                    "Mixed Java usage queries"
                );
                let Some(path) = &target.path else { continue };
                if !visible_source(self, &access, path, cx) {
                    continue;
                }
                let Some(absolute) = self.absolute_path(path, cx) else {
                    continue;
                };
                if target.uri.to_file_path().ok().as_deref() != Some(absolute.as_path()) {
                    continue;
                }
                let (_, ranges) = files.entry(absolute).or_insert_with(|| {
                    let current = self
                        .get_open_buffer(path, cx)
                        .map(|buffer| buffer.read(cx).as_text_snapshot().as_rope().clone());
                    (current, Vec::new())
                });
                ranges.push((index, target.range));
            }
            anyhow::Ok(files)
        })();
        let query = query.clone();
        let fs = self.fs().clone();
        let count = targets.len();
        cx.spawn(async move |project, cx| {
            let inputs = inputs?;
            let snippets = cx
                .background_spawn(async move {
                    let mut snippets = vec![None; count];
                    for (path, (document, ranges)) in inputs {
                        let text = match document {
                            Some(text) => text,
                            None => match super::source::read_document(&path, &fs).await {
                                Ok(text) => text,
                                Err(error) => {
                                    log::debug!(
                                        "Skipped an unavailable Java usage preview: {error}"
                                    );
                                    continue;
                                }
                            },
                        };
                        for (index, range) in ranges {
                            if let Some(target) = snippets.get_mut(index) {
                                *target = super::source::snippet(&text, range);
                            }
                        }
                    }
                    snippets
                })
                .await;
            project.update(cx, |project, cx| {
                revision.validate(project, &query, cx)?;
                let access =
                    Access::new(project, query.tree, cx).context("Missing Java worktree")?;
                Ok(snippets
                    .into_iter()
                    .zip(targets)
                    .map(|(entry, target)| {
                        entry.filter(|_| {
                            target
                                .path
                                .is_some_and(|path| visible_source(project, &access, &path, cx))
                        })
                    })
                    .collect())
            })?
        })
    }

    pub fn open_java_usage(
        &mut self,
        query: &JavaSymbol,
        usage: JavaUsage,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        let query = query.clone();
        let fs = self.fs().clone();
        let revision = usage.revision.clone();
        cx.spawn(async move |project, cx| {
            let validate = |project: &Project, cx: &mut App| -> Result<()> {
                revision.validate(project, &query, cx)?;
                if let Some(path) = &usage.path {
                    let access =
                        Access::new(project, query.tree, cx).context("Missing Java worktree")?;
                    ensure!(
                        path.worktree_id == query.tree
                            && visible_source(project, &access, path, cx),
                        "Java usage target is unavailable"
                    );
                }
                Ok(())
            };
            if let Some(path) = &usage.path {
                let root = project.update(cx, |project, cx| {
                    validate(project, cx)?;
                    Ok::<_, anyhow::Error>(
                        project
                            .worktree_for_id(query.tree, cx)
                            .context("Missing worktree")?
                            .read(cx)
                            .abs_path(),
                    )
                })??;
                let absolute = usage
                    .uri
                    .to_file_path()
                    .ok()
                    .context("Invalid Java target")?;
                let canonical = fs.canonicalize(&absolute).await?;
                ensure!(
                    canonical.starts_with(fs.canonicalize(&root).await?)
                        && util::paths::SanitizedPath::new(&canonical).as_path() == absolute
                        && root.join(path.path.as_std_path()) == absolute,
                    "External Java target"
                );
                ensure!(
                    project.update(cx, |project, cx| project
                        .worktree_for_id(query.tree, cx)
                        .is_some_and(|tree| tree.read(cx).abs_path() == root))?,
                    "Java worktree changed"
                );
            }
            let buffer = project
                .update(cx, |project, cx| {
                    validate(project, cx)?;
                    Ok::<_, anyhow::Error>(if let Some(path) = usage.path.clone() {
                        project.open_buffer(path, cx)
                    } else {
                        project.open_local_buffer_via_lsp(usage.uri.clone(), query.server_id, cx)
                    })
                })??
                .await?;
            project.update(cx, |project, cx| {
                validate(project, cx)?;
                if usage.path.is_some() {
                    let target = buffer
                        .read(cx)
                        .file()
                        .context("Missing Java usage target")?;
                    ensure!(
                        !target.is_private()
                            && target.as_local().is_some_and(
                                |file| Some(file.abs_path(cx)) == usage.uri.to_file_path().ok()
                            ),
                        "Java usage target changed"
                    );
                }
                anyhow::Ok(())
            })??;
            Ok(buffer)
        })
    }
}

impl JavaHierarchyQuery {
    pub fn symbol(&self) -> &JavaSymbol {
        &self.symbol
    }

    pub fn current_server(&self, project: &Project, cx: &mut App) -> Result<Arc<LanguageServer>> {
        ensure!(
            Root::capture(project, self.symbol.tree, cx).as_ref() == Some(&self.root)
                && self.visible(project, self.symbol.uri(), cx)
                && *self.revision == UsageRevision::capture(project, &self.symbol, cx)?,
            "Java hierarchy changed"
        );
        let server = self.symbol.current_server(project, cx)?;
        ensure!(server.is_connected(), "JDT LS stopped");
        Ok(server)
    }

    fn visible(&self, project: &Project, uri: &Uri, cx: &App) -> bool {
        if uri.scheme() == "jdt" {
            return class_title(uri).is_ok();
        }
        let Some(file) = uri.to_file_path().ok() else {
            return false;
        };
        let Some(path) = project.find_project_path(&file, cx) else {
            return false;
        };
        path.worktree_id == self.symbol.tree
            && !WorktreeSettings::get(Some((&path).into()), cx).is_path_hidden(&path.path)
            && Access::new(project, self.symbol.tree, cx)
                .is_some_and(|access| visible_source(project, &access, &path, cx))
            && project.get_open_buffer(&path, cx).is_none_or(|buffer| {
                let buffer = buffer.read(cx);
                !buffer.has_conflict() && buffer.file().is_some_and(|file| !file.is_private())
            })
    }

    pub fn target(
        &self,
        project: &Project,
        uri: &Uri,
        range: lsp::Range,
        cx: &App,
    ) -> Option<JavaUsage> {
        if !self.visible(project, uri, cx) {
            return None;
        }
        let tree = project.worktree_for_id(self.symbol.tree, cx)?.read(cx);
        let model = project
            .java_project(self.symbol.tree)
            .and_then(|state| state.snapshot());
        JavaUsage::from_location(
            WireLocation {
                uri: uri.as_str().to_owned(),
                range,
            },
            &tree.snapshot(),
            model.map(Arc::as_ref),
            self.revision.clone(),
        )
    }
}

impl JavaSymbol {
    pub fn spelling(&self) -> &str {
        &self.spelling
    }

    pub fn worktree_id(&self) -> WorktreeId {
        self.tree
    }
    pub fn server_id(&self) -> LanguageServerId {
        self.server_id
    }

    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    pub fn current_server(&self, project: &Project, cx: &mut App) -> Result<Arc<LanguageServer>> {
        let current = project.java_symbol(self.source.clone(), self.anchor, cx)?;
        ensure!(
            self.spelling == current.spelling
                && self.uri == current.uri
                && self.tree == current.tree
                && Weak::ptr_eq(&self.server, &current.server),
            "Java source or JDT LS changed"
        );
        self.server.upgrade().context("JDT LS stopped")
    }
}

impl JavaUsages {
    pub fn is_partial(&self) -> bool {
        self.partial || self.omitted > 0
    }

    fn collect(
        references: Vec<WireLocation>,
        tree: &worktree::Snapshot,
        model: Option<&JavaProjectSnapshot>,
        revision: Arc<UsageRevision>,
    ) -> Self {
        let mut result = Self {
            partial: model.is_none_or(|model| {
                model.modules().any(|module| {
                    module.unresolved_entries != 0
                        || !model.unresolved_dependencies(&module.directory).is_empty()
                })
            }),
            ..Self::default()
        };
        for location in references {
            match JavaUsage::from_location(location, tree, model, revision.clone()) {
                Some(item) if item.path.is_some() => result.project.push(item),
                Some(item) => result.libraries.push(item),
                None => result.omitted += 1,
            }
        }
        for items in [&mut result.project, &mut result.libraries] {
            items.sort_unstable_by(|a, b| {
                a.module
                    .cmp(&b.module)
                    .then_with(|| a.label.cmp(&b.label))
                    .then_with(|| a.uri.as_str().cmp(b.uri.as_str()))
                    .then_with(|| a.range.start.cmp(&b.range.start))
                    .then_with(|| a.range.end.cmp(&b.range.end))
            });
            items.dedup();
        }
        result
    }
}

impl JavaUsage {
    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    fn from_location(
        location: WireLocation,
        tree: &worktree::Snapshot,
        model: Option<&JavaProjectSnapshot>,
        revision: Arc<UsageRevision>,
    ) -> Option<Self> {
        let WireLocation { uri, range } = location;
        let uri = super::parse_java_uri(&uri)?;
        if range.start > range.end {
            return None;
        }
        if uri.scheme() == "jdt" {
            return Some(Self {
                label: class_title(&uri).ok()?,
                module: None,
                scope: JavaUsageScope::Library,
                generated: false,
                source_set: None,
                path: None,
                uri,
                range,
                revision,
            });
        }
        let absolute = uri.to_file_path().ok()?;
        let relative = RelPath::new(
            absolute.strip_prefix(tree.abs_path()).ok()?,
            tree.path_style(),
        )
        .ok()?;
        if relative.extension() != Some("java")
            || tree
                .entry_for_path(&relative)
                .is_some_and(|entry| entry.is_external)
        {
            return None;
        }
        let owner = model.and_then(|model| model.source_ownership(&absolute));
        let module = owner.map(|(module, _)| module);
        let root = owner.and_then(|(_, root)| root);
        Some(Self {
            label: relative.as_unix_str().to_owned(),
            path: Some(ProjectPath {
                worktree_id: tree.id(),
                path: relative.into(),
            }),
            module: module.and_then(|module| {
                module
                    .name
                    .clone()
                    .or_else(|| module_name(&module.directory))
            }),
            scope: match root {
                Some(root) if root.test => JavaUsageScope::Test,
                Some(_) => JavaUsageScope::Production,
                None => JavaUsageScope::Unknown,
            },
            generated: root.is_some_and(|root| root.generated.is_some()),
            source_set: root.and_then(|root| root.source_set.clone()),
            uri,
            range,
            revision,
        })
    }
}

fn module_name(module: &Path) -> Option<String> {
    module.file_name()?.to_str().map(str::to_owned)
}
