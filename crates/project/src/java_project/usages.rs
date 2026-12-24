use super::JavaProjectSnapshot;
use crate::{
    Project, ProjectPath, WorktreeId, java_runtime::JDTLS, lsp_store::java::class_title,
    project_settings::ProjectSettings,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, ToPointUtf16, point_to_lsp};
use lsp::{LanguageServer, LanguageServerId, Uri};
use settings::Settings as _;
use std::{
    path::Path,
    sync::{Arc, Weak},
};
use text::Anchor;
use util::rel_path::RelPath;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JavaUsage {
    pub module: Option<String>,
    pub label: String,
    pub range: lsp::Range,
    uri: Uri,
    path: Option<ProjectPath>,
}

#[derive(Default)]
pub struct JavaUsages {
    pub project: Vec<JavaUsage>,
    pub libraries: Vec<JavaUsage>,
    pub omitted: usize,
}

impl Project {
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
            let usages = cx
                .background_spawn(async move {
                    JavaUsages::collect(references, &tree, model.as_deref())
                })
                .await;
            project.update(cx, |project, cx| {
                query.current_server(project, cx)?;
                ensure!(
                    document.version() == query.source.read(cx).as_text_snapshot().version(),
                    "Java source changed during search"
                );
                Ok(usages)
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
        cx.spawn(async move |project, cx| {
            if let Some(path) = &usage.path {
                let root = project.update(cx, |project, cx| {
                    query.current_server(project, cx)?;
                    ensure!(path.worktree_id == query.tree, "Java worktree changed");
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
                    canonical.starts_with(fs.canonicalize(&root).await?),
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
                    query.current_server(project, cx)?;
                    Ok::<_, anyhow::Error>(if let Some(path) = usage.path {
                        project.open_buffer(path, cx)
                    } else {
                        project.open_local_buffer_via_lsp(usage.uri, query.server_id, cx)
                    })
                })??
                .await?;
            project.update(cx, |project, cx| query.current_server(project, cx))??;
            Ok(buffer)
        })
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
    fn collect(
        references: Vec<WireLocation>,
        tree: &worktree::Snapshot,
        model: Option<&JavaProjectSnapshot>,
    ) -> Self {
        let mut result = Self::default();
        for location in references {
            match JavaUsage::from_location(location, tree, model) {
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
                path: None,
                uri,
                range,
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
        let module = model.and_then(|model| {
            let [owner] = model.owners(&absolute) else {
                return None;
            };
            model
                .module(&owner.module)?
                .name
                .clone()
                .or_else(|| module_name(&owner.module))
        });
        Some(Self {
            label: relative.as_unix_str().to_owned(),
            path: Some(ProjectPath {
                worktree_id: tree.id(),
                path: relative.into(),
            }),
            module,
            uri,
            range,
        })
    }
}

fn module_name(module: &Path) -> Option<String> {
    module.file_name()?.to_str().map(str::to_owned)
}
