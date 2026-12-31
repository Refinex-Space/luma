//! Read-only JVM inspection. All paths and tools are resolved by the host.
//! A class file is always data, never an entry on the reader's classpath.

mod classfile;
mod dumps;
mod runtime;
#[cfg(test)]
mod tests;
mod tools;
pub(crate) use tools::{persistence_jdk, read_persistence};

pub use runtime::{JvmTarget, check_options};

use crate::{
    Project, WorktreeId,
    java_project::{JavaImportStatus, JavaPathKind, JavaProjectSnapshot},
    java_runtime::{self, JdkInstallation},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Task};
use serde::Deserialize;
use settings::{Settings as _, SettingsLocation};
use std::{
    fs::File,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};
use util::{paths::SanitizedPath, rel_path::RelPath};
use worktree::WorktreeSettings;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    File(PathBuf),
    Source {
        path: PathBuf,
        position: text::PointUtf16,
    },
}

impl Input {
    fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Source { path, .. } => path,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Class,
    Heap,
    Threads,
    Recording,
    Runtime,
    Options,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Row {
    pub label: String,
    pub value: String,
    pub line: Option<u32>,
}
impl Row {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            line: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Section {
    pub title: String,
    pub rows: Vec<Row>,
}

impl Section {
    pub fn new(title: impl Into<String>, rows: Vec<Row>) -> Self {
        Self {
            title: title.into(),
            rows,
        }
    }
}

#[derive(Debug)]
pub struct Report {
    pub title: String,
    pub kind: Kind,
    pub sections: Vec<Section>,
    pub source: Option<PathBuf>,
    pub target: Option<u16>,
    pub omitted: usize,
    pub warnings: Vec<String>,
    origin: Option<classfile::Origin>,
    class: Option<PathBuf>,
}

impl Report {
    pub fn class_path(&self) -> Option<&Path> {
        self.class.as_deref()
    }
    fn new(title: impl Into<String>, kind: Kind, sections: Vec<Section>) -> Self {
        Self {
            title: title.into(),
            kind,
            sections,
            source: None,
            target: None,
            omitted: 0,
            warnings: Vec::new(),
            origin: None,
            class: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(count: usize) -> Arc<Self> {
        let rows = (0..count)
            .map(|id| Row {
                label: id.to_string(),
                value: format!("instruction {id}"),
                line: Some(id as u32 + 1),
            })
            .collect();
        Arc::new(Self::new(
            "Sample.class",
            Kind::Class,
            vec![Section::new("Bytecode", rows)],
        ))
    }
}

type Cancel = Arc<AtomicBool>;

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Acquire),
        "{}",
        i18n::t("JVM inspection cancelled")
    );
    Ok(())
}

struct Pending(Option<Cancel>);
impl Pending {
    fn finish(mut self) {
        self.0.take();
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

fn on_restriction(
    project: &Project,
    cancel: &Cancel,
    cx: &mut Context<Project>,
) -> Result<gpui::Subscription> {
    let trust = TrustedWorktrees::try_get_global(cx)
        .context(i18n::t("JVM inspection requires a trusted local project"))?;
    let store = project.worktree_store().downgrade();
    let cancel = cancel.clone();
    Ok(cx.subscribe(&trust, move |_, _, event, _| {
        if matches!(event,TrustedWorktreesEvent::Restricted(changed,_) if *changed==store) {
            cancel.store(true, Ordering::Release);
        }
    }))
}

fn trusted(project: &Project, tree: WorktreeId, cx: &mut App) -> Result<()> {
    let trust = TrustedWorktrees::try_get_global(cx)
        .context(i18n::t("JVM inspection requires a trusted local project"))?;
    ensure!(
        project.is_local()
            && !project.is_shared()
            && project.worktree_for_id(tree, cx).is_some_and(|t| {
                let t = t.read(cx);
                t.is_local() && t.is_visible() && !t.is_single_file()
            })
            && trust.update(cx, |trust, cx| trust.can_trust(
                &project.worktree_store(),
                tree,
                cx
            )),
        "{}",
        i18n::t("JVM inspection requires a trusted local project")
    );
    Ok(())
}

#[derive(Clone)]
struct Scope {
    tree: WorktreeId,
    root: Arc<Path>,
    roots: Vec<PathBuf>,
    settings: WorktreeSettings,
    files: worktree::Snapshot,
    fs: Arc<dyn fs::Fs>,
    jdks: settings::JdkSettingsContent,
    model: Option<Arc<JavaProjectSnapshot>>,
}

impl Scope {
    fn new(project: &Project, path: &Path, cx: &mut App) -> Result<Self> {
        let tree = project
            .find_project_path(path, cx)
            .context(i18n::t("Choose a file inside the active worktree"))?
            .worktree_id;
        trusted(project, tree, cx)?;
        let handle = project
            .worktree_for_id(tree, cx)
            .context("Missing JVM worktree")?;
        let files = handle.read(cx);
        let root = files.abs_path();
        let settings = WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: tree,
                path: RelPath::empty(),
            }),
            cx,
        )
        .clone();
        let model = project
            .java_project(tree)
            .filter(|s| s.status() == &JavaImportStatus::Ready)
            .and_then(|s| s.snapshot())
            .filter(|m| m.root == root)
            .cloned();
        let scope = Self {
            tree,
            root,
            roots: java_runtime::local_roots(&project.worktree_store(), cx),
            settings,
            files: files.snapshot(),
            fs: project.fs().clone(),
            jdks: java_runtime::jdk_settings(cx),
            model,
        };
        scope.allow(path)?;
        Ok(scope)
    }

    fn allow(&self, path: &Path) -> Result<()> {
        let message = i18n::t("JVM file is private, excluded, linked or outside the worktree");
        let relative = path.strip_prefix(&self.root).ok().context(message)?;
        ensure!(
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                && !self.roots.iter().any(|root| root != self.root.as_ref()
                    && root.starts_with(&self.root)
                    && path.starts_with(root)),
            "{message}"
        );
        let relative = RelPath::new(relative, self.files.path_style())
            .ok()
            .context(message)?;
        ensure!(
            !self.settings.is_path_private(&relative)
                && !self.settings.is_path_excluded(&relative)
                && relative
                    .ancestors()
                    .all(|name| self
                        .files
                        .entry_for_path(name)
                        .is_none_or(|entry| !entry.is_external
                            && !entry.is_private
                            && entry.canonical_path.is_none())),
            "{message}"
        );
        // A direct pick can name a dump ignored by Git. Implicit lookups are
        // restricted to JDT output directories or visible source roots.
        if path.extension().is_some_and(|s| s == "java") {
            ensure!(!self.files.is_path_ignored(&relative), "{message}");
        }
        Ok(())
    }

    fn open(&self, path: &Path) -> Result<File> {
        self.allow(path)?;
        let message = i18n::t("Cannot open a regular, unlinked JVM file");
        let metadata = path.symlink_metadata().ok().context(message)?;
        ensure!(
            metadata.is_file()
                && SanitizedPath::new(&path.canonicalize().ok().context(message)?).as_path()
                    == path,
            "{message}"
        );
        let file = File::open(path).ok().context(message)?;
        let actual = fs::FileHandle::current_path(&file, &self.fs)
            .ok()
            .context(message)?;
        ensure!(
            file.metadata()?.is_file() && SanitizedPath::new(&actual).as_path() == path,
            "{message}"
        );
        Ok(file)
    }

    fn current(&self, project: &Project, path: &Path, cx: &mut App) -> Result<()> {
        let current = Self::new(project, path, cx)?;
        ensure!(
            current.tree == self.tree
                && self.root == current.root
                && match (&self.model, &current.model) {
                    (Some(previous), Some(now)) => Arc::ptr_eq(previous, now),
                    (None, None) => true,
                    _ => false,
                },
            "{}",
            i18n::t("Java project changed. Inspect the file again.")
        );
        Ok(())
    }
}

fn kind(path: &Path) -> Result<Kind> {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "class" => Ok(Kind::Class),
        "hprof" => Ok(Kind::Heap),
        "jfr" => Ok(Kind::Recording),
        "threads" | "tdump" | "threaddump" | "dump" | "log" | "txt" => Ok(Kind::Threads),
        _ => anyhow::bail!(
            "{}",
            i18n::t("Choose a class, heap dump, thread dump or flight recording")
        ),
    }
}

fn dump_error(error: anyhow::Error) -> anyhow::Error {
    match error.to_string().as_str() {
        "Invalid or truncated HPROF dump" => {
            anyhow::anyhow!(i18n::t("Invalid or truncated HPROF dump"))
        }
        "Unsupported HPROF format" => anyhow::anyhow!(i18n::t("Unsupported HPROF format")),
        "Cannot read HPROF dump" => anyhow::anyhow!(i18n::t("Cannot read HPROF dump")),
        "Invalid or truncated HotSpot thread dump" => {
            anyhow::anyhow!(i18n::t("Invalid or truncated HotSpot thread dump"))
        }
        "Thread dump line too long" => anyhow::anyhow!(i18n::t("Thread dump line too long")),
        "Cannot read thread dump" => anyhow::anyhow!(i18n::t("Cannot read thread dump")),
        "Canceled" => anyhow::anyhow!(i18n::t("JVM inspection cancelled")),
        _ => error,
    }
}

async fn offline(
    scope: &Scope,
    path: &Path,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<Report> {
    check(cancel)?;
    let kind = kind(path)?;
    let file = scope.open(path)?;
    let stamp = Stamp::read(&file)?;
    let mut report = if kind == Kind::Recording {
        tools::recording(scope, file, cancel, executor).await?
    } else {
        let sections = match kind {
            Kind::Heap => dumps::heap(file, cancel).map_err(dump_error)?,
            Kind::Threads => dumps::threads(file, cancel).map_err(dump_error)?,
            _ => anyhow::bail!("Invalid dump format"),
        };
        Report::new("JVM", kind, sections)
    };
    check(cancel)?;
    ensure!(
        stamp == Stamp::read(&scope.open(path)?)?,
        "{}",
        i18n::t("JVM file changed during analysis")
    );
    report.title = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid JVM filename")?
        .to_owned();
    Ok(report)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: SystemTime,
}
impl Stamp {
    fn read(file: &File) -> Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            size: meta.len(),
            modified: meta.modified()?,
        })
    }
}

impl Project {
    pub fn inspect_jvm(
        &self,
        input: Input,
        release: Option<u16>,
        cancel: Cancel,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<Report>>> {
        let mut prepare = || -> Result<_> {
            check(&cancel)?;
            let scope = Scope::new(self, input.path(), cx)?;
            let subscription = on_restriction(self, &cancel, cx)?;
            let symbols = classfile::request(self, &scope, &input, cx)?;
            Ok((scope, subscription, symbols))
        };
        let (scope, subscription, symbols) = match prepare() {
            Ok(ready) => ready,
            Err(error) => return Task::ready(Err(error)),
        };
        let executor = cx.background_executor().clone();
        cx.spawn(async move |project, cx| {
            let _subscription = subscription;
            let pending = Pending(Some(cancel.clone()));
            let symbol = match symbols {
                Some(task) => task.await?,
                None => None,
            };
            check(&cancel)?;
            project.update(cx, |project, cx| scope.current(project, input.path(), cx))??;
            let work = scope.clone();
            let path = input.path().to_owned();
            let background_cancel = cancel.clone();
            let result = cx
                .background_spawn(async move {
                    if matches!(input, Input::Source { .. }) || kind(input.path())? == Kind::Class {
                        classfile::inspect(
                            &work,
                            input,
                            symbol,
                            release,
                            &background_cancel,
                            &executor,
                        )
                        .await
                    } else {
                        offline(&work, input.path(), &background_cancel, &executor).await
                    }
                })
                .await;
            check(&cancel)?;
            let mut report = result?;
            project.update(cx, |project, cx| {
                scope.current(project, &path, cx)?;
                if let Some(class) = report.class_path() {
                    scope.current(project, class, cx)?;
                }
                if let Some(source) = &report.source
                    && (scope.current(project, source, cx).is_err()
                        || classfile::dirty(project, source, cx))
                {
                    report.source = None;
                    report.origin = None;
                    report
                        .warnings
                        .push(i18n::t("The source is unavailable or has unsaved changes.").into());
                }
                anyhow::Ok(())
            })??;
            pending.finish();
            Ok(Arc::new(report))
        })
    }
}
