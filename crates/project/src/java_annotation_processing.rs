//! Processor configurations from the build and generated symbols from JDT are
//! different observations. A configured processor need not have run successfully.
use crate::{
    java_project::{JavaModule, JavaOrigin, JavaProjectKind, JavaProjectSnapshot, JavaRootKind},
    maven::{MavenModel, MavenProcessing},
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessingSet {
    pub source_set: String,
    pub test: bool,
    pub generated: Option<PathBuf>,
    pub proc_mode: Option<String>,
    #[serde(default)]
    pub processors: Vec<String>,
    #[serde(default)]
    pub path: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    pub compiler: Option<u32>,
    #[serde(default)]
    pub incomplete: bool,
}

pub(crate) fn class_name(name: &str) -> bool {
    name.len() <= 512
        && name.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$'))
                && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
        })
}

impl ProcessingSet {
    pub(crate) fn validate_gradle(
        &self,
        module: &JavaModule,
        sources: &BTreeSet<(&str, bool)>,
    ) -> Result<()> {
        ensure!(
            sources.contains(&(self.source_set.as_str(), self.test))
                && !self.source_set.is_empty()
                && self.source_set.len() <= 160
                && !self.source_set.chars().any(char::is_control)
                && self.path.len() <= 512
                && self.processors.len() <= 128
                && self.providers.len() <= 512
                && self
                    .processors
                    .iter()
                    .chain(&self.providers)
                    .all(|name| class_name(name))
                && self
                    .proc_mode
                    .as_deref()
                    .is_none_or(|m| matches!(m, "none" | "only" | "full"))
                && self.path.iter().all(|name| name.len() <= 1024
                    && !name.is_empty()
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:+-".contains(&c)))
                && self.generated.as_ref().is_none_or(|p| p.is_absolute()
                    && p.starts_with(&module.directory)
                    && p != &module.directory
                    && !p.components().any(|c| c == Component::ParentDir)),
            "Invalid Gradle annotation processing model"
        );
        Ok(())
    }
}

impl From<&MavenProcessing> for ProcessingSet {
    fn from(value: &MavenProcessing) -> Self {
        Self {
            source_set: if value.test { "test" } else { "main" }.into(),
            test: value.test,
            generated: value.generated.clone(),
            proc_mode: value.proc_mode.clone(),
            processors: value.processors.clone(),
            path: value.path.clone(),
            incomplete: value.incomplete,
            ..Self::default()
        }
    }
}

impl JavaProjectSnapshot {
    pub fn annotation_processing(&self, module: &Path) -> &[ProcessingSet] {
        self.processing.get(module).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn with_maven_processing(&self, models: &[Arc<MavenModel>]) -> Result<Self> {
        let mut inputs = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for module in models.iter().flat_map(|model| &model.modules) {
            let Some(directory) = module.directory() else {
                continue;
            };
            if !self
                .module(directory)
                .is_some_and(|m| m.kind == JavaProjectKind::Maven)
            {
                continue;
            }
            let sets = module
                .annotation_processing
                .iter()
                .map(ProcessingSet::from)
                .collect::<Vec<_>>();
            if let Some(old) = inputs.insert(directory.to_owned(), sets.clone())
                && old != sets
            {
                ambiguous.insert(directory.to_owned());
            }
        }
        inputs.retain(|directory, sets| !sets.is_empty() && !ambiguous.contains(directory));
        let mut model = self.clone();
        model.add_processor_paths(inputs)?;
        Ok(model)
    }

    pub fn generated_java_root(&self, path: &Path) -> Option<&crate::java_project::JavaSourceRoot> {
        let [owner] = self.owners(path) else {
            return None;
        };
        let module = self.module(&owner.module)?;
        module
            .roots
            .iter()
            .filter(|r| path.starts_with(&r.path))
            .max_by_key(|r| r.path.components().count())
            .filter(|root| self.valid_generated_root(module, root))
    }
}

use crate::{
    Project, WorktreeId,
    java_project::{JavaImportStatus, JavaPathKind},
    java_runtime::{self, JdkRole},
    maven::MavenStatus,
};
use anyhow::Context as _;
use gpui::{App, AppContext as _, Context, Task};
use lsp::{LanguageServer, LanguageServerId};

use std::{sync::Weak, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowKind {
    Processor,
    Root,
    GeneratedType,
    GeneratedMember,
    Origin,
    Diagnostic,
}

#[derive(Clone, Debug)]
pub struct ProcessingLocation {
    pub path: PathBuf,
    pub range: lsp::Range,
}

#[derive(Clone, Debug)]
pub struct ProcessingRow {
    pub kind: RowKind,
    pub title: String,
    pub detail: String,
    pub location: Option<ProcessingLocation>,
}

#[derive(Debug)]
pub struct ProcessingReport {
    pub module: String,
    pub source_set: String,
    pub build: JavaProjectKind,
    pub rows: Vec<ProcessingRow>,
    pub incomplete: bool,
    origin: Option<Origin>,
    files: BTreeMap<PathBuf, [u8; 32]>,
}

#[derive(Debug)]
struct Origin {
    source: PathBuf,
    tree: WorktreeId,
    server: LanguageServerId,
    snapshot: Weak<JavaProjectSnapshot>,
    revision: u64,
}

impl ProcessingReport {
    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(rows: Vec<ProcessingRow>) -> Arc<Self> {
        Arc::new(Self {
            module: "example".to_owned(),
            source_set: "main".to_owned(),
            build: JavaProjectKind::Gradle,
            rows,
            incomplete: false,
            origin: None,
            files: BTreeMap::new(),
        })
    }

    fn row(&mut self, kind: RowKind, title: impl Into<String>, detail: impl Into<String>) {
        self.rows.push(ProcessingRow {
            kind,
            title: title.into(),
            detail: detail.into(),
            location: None,
        });
    }
    fn issue(&mut self, title: &str, detail: impl Into<String>) {
        self.row(RowKind::Diagnostic, title, detail);
    }
}

struct Scope {
    tree: WorktreeId,
    server: Arc<LanguageServer>,
    model: Arc<JavaProjectSnapshot>,
    module: PathBuf,
    root: crate::java_project::JavaSourceRoot,
    access: crate::java_project::generated::Access,
    fs: Arc<dyn fs::Fs>,
    repository: Option<PathBuf>,
    compiler: Option<PathBuf>,
    runner: Option<String>,
    errors: Vec<String>,
    diagnostics: Vec<lsp::Range>,
    failed: bool,
    stale: bool,
    revision: u64,
}

impl Scope {
    fn new(project: &Project, path: &Path, cx: &mut App) -> Result<Self> {
        let message = i18n::t("Open a saved Java source in a trusted local module.");
        ensure!(
            project.is_local()
                && !project.is_shared()
                && path.extension().is_some_and(|v| v == "java"),
            "{message}"
        );
        let location = project.find_project_path(path, cx).context(message)?;
        let tree = location.worktree_id;
        let mut states = project.java_projects_for_worktree(tree);
        let (id, state) = states.next().context(message)?;
        ensure!(
            states.next().is_none() && state.status() == &JavaImportStatus::Ready,
            "{}",
            i18n::t("Wait for Java project import before inspecting processors.")
        );
        let model = state.snapshot().context(message)?.clone();
        let [owner] = model.owners(path) else {
            anyhow::bail!("{message}")
        };
        ensure!(
            matches!(owner.kind, JavaPathKind::Root(JavaRootKind::Source)),
            "{message}"
        );
        let module = owner.module.clone();
        let item = model.module(&module).context(message)?;
        let root = item
            .roots
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
            .context(message)?
            .clone();
        let handle = project.worktree_for_id(tree, cx).context(message)?;
        let worktree = handle.read(cx);
        ensure!(worktree.abs_path() == model.root, "{message}");
        let access =
            crate::java_project::generated::Access::new(project, tree, cx).context(message)?;
        let server = project
            .lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(id, tree, cx))?;
        let mut repository = None;
        let mut errors = Vec::new();
        let diagnostics = project
            .lsp_store()
            .read(cx)
            .java_inspection_diagnostics(&location)
            .into_iter()
            .filter(|(server, entry)| {
                *server == id
                    && entry.diagnostic.is_primary
                    && entry.diagnostic.severity == lsp::DiagnosticSeverity::ERROR
            })
            .take(128)
            .map(|(_, entry)| {
                lsp::Range::new(
                    language::point_to_lsp(entry.range.start.0),
                    language::point_to_lsp(entry.range.end.0),
                )
            })
            .collect();
        let mut runner = None;
        let mut failed = false;
        let mut stale = false;
        if item.kind == JavaProjectKind::Maven
            && let Some(store) = &project.maven
        {
            let store = store.read(cx);
            if let Some(reactor) = store
                .roots()
                .filter(|r| module.starts_with(&r.directory))
                .max_by_key(|r| r.directory.components().count())
            {
                if let Some(maven) = reactor.model.as_ref()
                    && maven.modules.iter().any(|m| m.directory() == Some(&module))
                {
                    repository = store.processing_repository(reactor, tree);
                }
                runner = reactor.runner_java_version.clone();
                stale = reactor.stale;
                failed = matches!(reactor.status, MavenStatus::Failed(_));
                if failed {
                    errors = reactor
                        .console
                        .iter()
                        .filter(|line| line.starts_with("[ERROR]"))
                        .take(100)
                        .cloned()
                        .collect();
                }
            }
        }
        let config = java_runtime::jdk_settings(cx);
        let binding =
            java_runtime::resolve_jdk(&config, &model.root, Some(&module), JdkRole::Compiler, None);
        let compiler = java_runtime::resolve_jdk(
            &config,
            &model.root,
            Some(&module),
            JdkRole::MavenToolchain,
            None,
        )
        .home
        .or_else(|| {
            let explicit =
                java_runtime::resolve_jdk(&config, &model.root, None, JdkRole::Compiler, None);
            if !binding.inherited {
                binding.home
            } else if !explicit.inherited {
                explicit.home
            } else {
                None
            }
        });
        let scope = Self {
            tree,
            server,
            model,
            module,
            root,
            access,
            repository,
            compiler,
            runner,
            errors,
            diagnostics,
            failed,
            stale,
            fs: project.fs().clone(),
            revision: state.generated_revision(),
        };
        ensure!(scope.allows(path) && !dirty(project, path, cx), "{message}");
        Ok(scope)
    }

    fn allows(&self, path: &Path) -> bool {
        self.access.allows(path)
    }
}

fn dirty(project: &Project, path: &Path, cx: &App) -> bool {
    project.opened_buffers(cx).iter().any(|buffer| {
        let buffer = buffer.read(cx);
        (buffer.is_dirty() || buffer.has_conflict())
            && buffer
                .file()
                .and_then(|file| file.as_local())
                .is_some_and(|file| file.abs_path(cx) == path)
    })
}

impl Project {
    pub fn processing_report_current(&self, report: &ProcessingReport, cx: &App) -> bool {
        let Some(origin) = &report.origin else {
            return cfg!(any(test, feature = "test-support"));
        };
        self.is_local()
            && !self.is_shared()
            && self
                .java_projects_for_worktree(origin.tree)
                .any(|(id, state)| {
                    id == origin.server
                        && state.status() == &JavaImportStatus::Ready
                        && state.generated_revision() == origin.revision
                        && state.snapshot().is_some_and(|snapshot| {
                            origin.snapshot.ptr_eq(&Arc::downgrade(snapshot))
                        })
                })
            && !dirty(self, &origin.source, cx)
    }
}

mod configuration;
mod gradle;
mod inspection;
pub(crate) use inspection::regular_path;

#[cfg(test)]
mod tests;
