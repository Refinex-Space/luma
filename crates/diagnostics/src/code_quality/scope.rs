use super::*;
use gpui::SharedString;
use project::{
    java_project::{JavaProjectSnapshot, JavaSemanticState, JavaSourceImpact},
    trusted_worktrees::WorktreeTrustVersion,
};
use std::{ops::Range, sync::Arc};
use text::{Point, PointUtf16};
use util::{paths::PathStyle, rel_path::RelPath};

/// A path can keep the same spelling across a branch change, a reimport or
/// access being revoked and granted again. None of those revalidates a fix.
#[derive(Clone, PartialEq)]
pub(super) struct Source {
    tree: EntityId,
    entry: project::Entry,
    trust: Option<(EntityId, WorktreeTrustVersion)>,
    repository: Option<(EntityId, Option<SharedString>, Option<SharedString>)>,
    java: Option<JavaSemanticState>,
    config: Config,
}

type FileIdentity = (project::ProjectEntryId, u64);

impl Source {
    pub(super) fn identity(&self) -> FileIdentity {
        (self.entry.id, self.entry.inode)
    }

    pub(super) fn within_limit(&self) -> bool {
        self.entry.size <= file_limit(&self.config) as u64
    }

    pub(super) fn capture(service: &QualityService, path: &Path, cx: &App) -> Option<Self> {
        let (location, _, config) = service.config(path, cx)?;
        let project = service.project.read(cx);
        let id = location.worktree_id;
        let tree = project.worktree_for_id(id, cx)?;
        let trust = if let Some(store) = TrustedWorktrees::try_get_global(cx) {
            let version =
                store
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), id, cx)?;
            Some((store.entity_id(), version))
        } else {
            None
        };
        let repository = project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&location, cx)
            .map(|(repo, _)| {
                let snapshot = repo.read(cx);
                (
                    repo.entity_id(),
                    snapshot
                        .branch
                        .as_ref()
                        .map(|branch| branch.ref_name.clone()),
                    snapshot
                        .head_commit
                        .as_ref()
                        .map(|commit| commit.sha.clone()),
                )
            });
        Some(Self {
            tree: tree.entity_id(),
            entry: project.entry_for_path(&location, cx)?.clone(),
            trust,
            repository,
            java: (language_for(path) == Some("java"))
                .then(|| project.java_semantic_state(id, None)),
            config,
        })
    }
}

impl FileResult {
    pub(super) fn source_current(&self, service: &QualityService, path: &Path, cx: &App) -> bool {
        let Some(source) = Source::capture(service, path, cx) else {
            return false;
        };
        self.source
            .as_ref()
            .is_some_and(|expected| *expected == source)
    }
}

#[derive(Clone, Copy)]
enum Progress {
    Waiting {
        exclusive: bool,
        retry: Option<FileIdentity>,
    },
    Checking {
        stamp: u64,
        entry: FileIdentity,
    },
    Report {
        stamp: u64,
        degraded: bool,
    },
    Stale,
    Failed(FileIdentity),
}

/// The file cache also receives automatic checks, Agent rechecks and Java reviews.
/// Only a worker started for this request can vouch for its coverage.
pub(super) struct Run {
    pub(super) id: u64,
    pub(super) scope: Scope,
    pub(super) java_only: bool,
    impact_tree: Option<project::WorktreeId>,
    discovering: bool,
    stopped: bool,
    files: BTreeMap<PathBuf, Progress>,
    regions: BTreeMap<PathBuf, Regions>,
    pub(super) omitted: usize,
    pub(super) limitation: Option<&'static str>,
    remaining: usize,
    reported: usize,
    failures: usize,
    degraded: usize,
}

impl Run {
    pub(super) fn new(id: u64, scope: Scope, java_only: bool) -> Self {
        Self {
            id,
            scope,
            java_only,
            impact_tree: None,
            discovering: true,
            stopped: false,
            files: BTreeMap::new(),
            regions: BTreeMap::new(),
            omitted: 0,
            limitation: None,
            remaining: 0,
            reported: 0,
            failures: 0,
            degraded: 0,
        }
    }

    pub(super) fn plan(
        &mut self,
        paths: &[PathBuf],
        shared: &std::collections::HashSet<PathBuf>,
        omitted: usize,
    ) {
        self.discovering = false;
        self.omitted += omitted;
        self.remaining = paths.len();
        self.files = paths
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    Progress::Waiting {
                        exclusive: !shared.contains(path),
                        retry: None,
                    },
                )
            })
            .collect();
    }

    pub(super) fn exclusive(&self, path: &Path) -> bool {
        matches!(
            self.files.get(path),
            Some(Progress::Waiting {
                exclusive: true,
                ..
            })
        )
    }

    pub(super) fn share(&mut self, path: &Path) {
        if let Some(Progress::Waiting { exclusive, .. }) = self.files.get_mut(path) {
            *exclusive = false;
        }
    }

    pub(super) fn failed_paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().filter_map(|(path, state)| {
            matches!(state, Progress::Failed(_)).then_some(path.as_path())
        })
    }

    pub(super) fn retrying(&self, path: &Path) -> bool {
        matches!(
            self.files.get(path),
            Some(Progress::Waiting { retry: Some(_), .. })
        )
    }

    pub(super) fn retry_matches(
        &self,
        service: &QualityService,
        path: &Path,
        location: &ProjectPath,
        source: &Source,
        cx: &App,
    ) -> bool {
        let Some(
            Progress::Failed(expected)
            | Progress::Waiting {
                retry: Some(expected),
                ..
            },
        ) = self.files.get(path)
        else {
            return true;
        };
        // Worktree ids can survive an atomic replacement at the same path.
        // A retry may pick up a correction in the open buffer, never a new inode.
        if source.identity() != *expected {
            return false;
        }
        match self.scope {
            Scope::Current | Scope::Visible => service.current.as_deref() == Some(path),
            Scope::Open => service.tracked.values().any(|(tracked, _)| tracked == path),
            Scope::Changes => {
                let project = service.project.read(cx);
                project
                    .get_open_buffer(location, cx)
                    .is_some_and(|buffer| buffer.read(cx).is_dirty())
                    || project
                        .git_store()
                        .read(cx)
                        .project_path_git_status(location, cx)
                        .is_some_and(|status| !status.is_deleted() && !status.is_ignored())
            }
            Scope::Affected | Scope::Directory(_) | Scope::Workspace => true,
        }
    }

    pub(super) fn start(&mut self, path: &Path, stamp: u64, entry: FileIdentity) {
        if self.stopped {
            return;
        }
        if matches!(self.files.get(path), Some(Progress::Report { .. })) {
            self.invalidate(path);
            self.recheck(path);
        }
        if let Some(state @ Progress::Waiting { .. }) = self.files.get_mut(path) {
            *state = Progress::Checking { stamp, entry };
        }
    }

    fn recheck(&mut self, path: &Path) {
        if !self.stopped
            && let Some(progress @ Progress::Stale) = self.files.get_mut(path)
        {
            *progress = Progress::Waiting {
                exclusive: false,
                retry: None,
            };
            self.remaining += 1;
        }
    }

    pub(super) fn finish(
        &mut self,
        path: &Path,
        stamp: u64,
        report: Option<&FileResult>,
        failed: bool,
    ) {
        let Some(progress) = self.files.get_mut(path) else {
            return;
        };
        let Progress::Checking {
            stamp: expected,
            entry,
        } = *progress
        else {
            return;
        };
        if stamp != expected || self.stopped {
            return;
        }
        self.remaining -= 1;
        *progress = if failed {
            self.failures += 1;
            Progress::Failed(entry)
        } else if let Some(report) = report.filter(|report| report.stamp == stamp) {
            let degraded = report.degraded.is_some();
            self.reported += 1;
            self.degraded += usize::from(degraded);
            Progress::Report { stamp, degraded }
        } else {
            Progress::Stale
        };
    }

    pub(super) fn invalidate(&mut self, path: &Path) {
        let Some(progress) = self.files.get_mut(path) else {
            return;
        };
        match *progress {
            Progress::Waiting { .. } | Progress::Checking { .. } => self.remaining -= 1,
            Progress::Report { degraded, .. } => {
                self.reported -= 1;
                self.degraded -= usize::from(degraded);
            }
            Progress::Failed(_) | Progress::Stale => return,
        }
        *progress = Progress::Stale;
    }

    pub(super) fn stop(&mut self) {
        self.stopped = true;
    }

    pub(super) fn activity(&self) -> PanelActivity {
        if self.stopped {
            PanelActivity::Stopped
        } else if self.discovering || self.remaining > 0 {
            PanelActivity::Running
        } else if self.failures > 0 {
            PanelActivity::Failed
        } else if self.limitation.is_some()
            || self.omitted > 0
            || self.degraded > 0
            || self.reported != self.files.len()
        {
            PanelActivity::Incomplete
        } else if self.files.is_empty() {
            PanelActivity::Idle
        } else {
            PanelActivity::Completed
        }
    }

    pub(super) fn includes(&self, path: &Path, stamp: u64) -> bool {
        matches!(self.files.get(path), Some(Progress::Report { stamp: expected, .. }) if *expected == stamp)
    }
}

pub(super) struct Candidate {
    pub(super) path: PathBuf,
    tree: project::WorktreeId,
    entry: project::Entry,
}

impl Candidate {
    fn current(&self, project: &Project, cx: &App) -> bool {
        project.worktree_for_id(self.tree, cx).is_some_and(|tree| {
            let tree = tree.read(cx);
            tree.entry_for_id(self.entry.id) == Some(&self.entry)
                && tree.absolutize(&self.entry.path) == self.path
        })
    }
}

#[derive(Default)]
pub(super) struct Discovery {
    pub(super) candidates: Vec<Candidate>,
    pub(super) omitted: usize,
    pub(super) limitation: Option<&'static str>,
}

impl Discovery {
    fn push(
        &mut self,
        path: PathBuf,
        tree: project::WorktreeId,
        entry: &project::Entry,
        active: Option<&Path>,
        limit: usize,
    ) {
        if self.candidates.len() == limit {
            self.omitted += 1;
            if active != Some(&path) {
                return;
            }
            self.candidates.pop();
        }
        self.candidates.push(Candidate {
            path,
            tree,
            entry: entry.clone(),
        });
    }
}

pub(super) struct Impact {
    tree: project::WorktreeId,
    model: Arc<JavaProjectSnapshot>,
    version: JavaSemanticState,
    changed: BTreeSet<PathBuf>,
}

impl Impact {
    pub(super) fn new(
        project: &Project,
        tree: project::WorktreeId,
        changed: BTreeSet<PathBuf>,
    ) -> Option<Self> {
        let version = project.java_semantic_state(tree, None);
        if !matches!(version, JavaSemanticState::Ready(_)) {
            return None;
        }
        Some(Self {
            tree,
            model: project.java_project(tree)?.snapshot()?.clone(),
            version,
            changed,
        })
    }
}

impl QualityService {
    pub(super) fn retry_failed(&mut self, request: u64, cx: &mut Context<Self>) {
        if self.request_id != request
            || self.blocked(cx).is_some()
            || self.activity() != PanelActivity::Failed
        {
            return;
        }
        let Some(run) = self.run.as_ref().filter(|run| {
            run.id == request
                && run.activity() == PanelActivity::Failed
                && run.failed_paths().next().is_some()
        }) else {
            return;
        };
        let visible = if matches!(run.scope, Scope::Visible) {
            let Some(visible) = self
                .viewport(cx)
                .filter(|(path, _)| run.failed_paths().next() == Some(path.as_path()))
            else {
                self.status = ui::t("No visible source range").into();
                cx.notify();
                return;
            };
            Some(visible)
        } else {
            None
        };
        let Some(run) = &mut self.run else {
            return;
        };
        if let Some((path, regions)) = visible {
            run.regions.insert(path, regions);
        }
        self.request_id += 1;
        run.id = self.request_id;
        for (path, state) in &mut run.files {
            if let Progress::Failed(entry) = *state {
                *state = Progress::Waiting {
                    exclusive: true,
                    retry: Some(entry),
                };
                run.failures -= 1;
                run.remaining += 1;
                self.pending.push_back(path.clone());
            }
        }
        self.last_error = None;
        self.failures = 0;
        self.skipped = 0;
        self.background_limitation = None;
        self.next(cx);
    }

    pub(super) fn scan_files(&mut self, scope: Scope, java_only: bool, cx: &mut Context<Self>) {
        if let Some(reason) = self.blocked(cx) {
            self.status = reason.into();
            cx.notify();
            return;
        }
        self.discovery = None;
        if let Some(previous) = self.run.take() {
            self.pending.retain(|path| !previous.exclusive(path));
        }
        self.request_id += 1;
        let request_id = self.request_id;
        self.run = Some(Run::new(request_id, scope.clone(), java_only));
        let limit = self.analysis_limit();
        let mut paths = Vec::new();
        let mut impact = None;
        match &scope {
            Scope::Visible => {
                if let Some((path, visible)) = self.viewport(cx) {
                    if let Some(run) = &mut self.run {
                        run.regions.insert(path.clone(), visible);
                    }
                    paths.push(path);
                } else if let Some(run) = &mut self.run {
                    run.limitation = Some(ui::t("No visible source range"));
                }
            }
            Scope::Current => paths.extend(self.current.clone()),
            Scope::Open => paths.extend(self.tracked.values().map(|(path, _)| path.clone())),
            Scope::Affected => {
                let origin = self
                    .current
                    .as_ref()
                    .filter(|path| language_for(path) == Some("java"))
                    .and_then(|path| {
                        self.config(path, cx)
                            .map(|(location, _, _)| (location.worktree_id, path))
                    });
                if let Some((tree, path)) = origin {
                    impact =
                        Impact::new(self.project.read(cx), tree, BTreeSet::from([path.clone()]));
                    paths.push(path.clone());
                    self.watch_java_model(tree, cx);
                    if let Some(run) = &mut self.run {
                        run.impact_tree = Some(tree);
                    }
                }
                if impact.is_none()
                    && let Some(run) = &mut self.run
                {
                    run.limitation = Some(ui::t("Java dependency graph unavailable"));
                }
            }
            Scope::Changes | Scope::Workspace | Scope::Directory(_) => {}
        }
        if matches!(
            scope,
            Scope::Changes | Scope::Workspace | Scope::Directory(_)
        ) || impact.is_some()
        {
            let worker = self.discover(scope, impact, java_only, cx);
            self.status = ui::t("Finding files…").into();
            self.discovery = Some(cx.spawn(async move |this, cx| {
                let files = worker.await;
                this.update(cx, |this, cx| {
                    if this.request_id != request_id || this.discovery.is_none() {
                        return;
                    }
                    this.discovery = None;
                    match files {
                        Ok(files) => this.enqueue_discovered(files, limit, true, cx),
                        Err(error) => {
                            if let Some(run) = &mut this.run {
                                run.discovering = false;
                                run.failures += 1;
                            }
                            this.last_outcome = PanelActivity::Failed;
                            this.status = error.to_string();
                            cx.notify();
                        }
                    }
                })
                .log_err();
            }));
            cx.notify();
            return;
        }
        if java_only {
            paths.retain(|path| language_for(path) == Some("java"));
        }
        self.enqueue_batch(
            paths,
            limit,
            matches!(scope, Scope::Current | Scope::Visible),
            true,
            cx,
        );
    }

    pub(super) fn prepare_discovery(
        &self,
        scope: &Scope,
        impact: Option<&Impact>,
        cx: &App,
    ) -> Task<Result<bool>> {
        if !matches!(
            scope,
            Scope::Directory(_) | Scope::Workspace | Scope::Affected
        ) {
            return Task::ready(Ok(true));
        }
        let directory = match scope {
            Scope::Directory(directory) => Some(directory.clone()),
            _ => None,
        };
        let tree = impact.map(|impact| impact.tree);
        let roots = impact.map(|impact| {
            let classify = impact.model.java_source_impact(&impact.changed);
            impact
                .model
                .modules()
                .flat_map(|module| &module.roots)
                .filter(|root| {
                    root.generated.is_none()
                        && (classify(&root.path) != JavaSourceImpact::Independent
                            || impact
                                .changed
                                .iter()
                                .any(|file| file.starts_with(&root.path)))
                })
                .map(|root| root.path.clone())
                .collect::<BTreeSet<_>>()
        });
        let policy = self.policy.clone();
        project::symbol_index::prepare_inspection_sources(
            &self.project,
            move |id, root, relative| {
                if tree.is_some_and(|tree| id != tree) || !policy.permits_directory(id, relative) {
                    return false;
                }
                let path = root.join(relative.as_std_path());
                let intersects =
                    |source: &Path| path.starts_with(source) || source.starts_with(&path);
                directory.as_deref().is_none_or(intersects)
                    && roots
                        .as_ref()
                        .is_none_or(|roots| roots.iter().any(|source| intersects(source)))
            },
            cx,
        )
    }

    fn discover(
        &self,
        scope: Scope,
        impact: Option<Impact>,
        java_only: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Discovery>> {
        let prepare = self.prepare_discovery(&scope, impact.as_ref(), cx);
        let request = self.request_id;
        cx.spawn(async move |this, cx| {
            let complete = prepare.await?;
            let worker = this.read_with(cx, |service, cx| {
                anyhow::ensure!(
                    service.request_id == request
                        && service.blocked(cx).is_none()
                        && service.policy.current_roots(service.project.read(cx), cx),
                    ui::t("Analysis target is no longer available")
                );
                Ok::<_, anyhow::Error>(service.find_files(&scope, java_only, impact, false, cx))
            })??;
            let mut files = worker.await;
            if !complete {
                files.limitation = Some(ui::t("Some folders have not been scanned"));
            }
            Ok(files)
        })
    }

    pub(super) fn analysis_limit(&self) -> usize {
        self.policy
            .user
            .config
            .max_files
            .unwrap_or(500)
            .clamp(1, 5000) as usize
    }

    pub(super) fn find_files(
        &self,
        scope: &Scope,
        java_only: bool,
        impact: Option<Impact>,
        automatic: bool,
        cx: &App,
    ) -> Task<Discovery> {
        let project = self.project.read(cx);
        let scope = scope.clone();
        let mut files = Discovery::default();
        let mut changes = BTreeSet::new();
        let mut repositories = Vec::new();
        if matches!(scope, Scope::Changes) {
            for buffer in project.opened_buffers(cx) {
                let buffer = buffer.read(cx);
                if buffer.is_dirty()
                    && let Some(path) = buffer_path(buffer, cx)
                {
                    changes.insert(path);
                }
            }
            for repository in project.repositories(cx).values() {
                let repository = repository.read(cx);
                if repository.scan_id == 0 || repository.pending_ops().next().is_some() {
                    files.limitation = Some(ui::t("Git status is updating"));
                }
                repositories.push(repository.snapshot());
            }
        }
        let trees = project
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                if impact
                    .as_ref()
                    .is_some_and(|impact| impact.tree != tree.id())
                {
                    return None;
                }
                let snapshot = tree.snapshot();
                if let Scope::Directory(directory) = &scope
                    && !directory.starts_with(snapshot.abs_path().as_ref())
                    && !snapshot.abs_path().starts_with(directory)
                {
                    return None;
                }
                if matches!(scope, Scope::Changes)
                    && !repositories.iter().any(|repo| {
                        snapshot
                            .abs_path()
                            .starts_with(repo.work_directory_abs_path.as_ref())
                    })
                {
                    files.limitation = Some(ui::t(
                        "Git unavailable in some roots · unsaved changes only there",
                    ));
                }
                // A model can certify its source sets, but unloaded folders
                // outside those sets can still contain unowned Java inputs.
                if tree.scan_id() != tree.completed_scan_id()
                    || ((automatic || impact.is_some()) && snapshot.deferred_scan_dir_count() > 0)
                {
                    files.limitation = Some(ui::t("Some folders have not been scanned"));
                }
                let allowed = project::symbol_index::source_scope(project, tree.id(), cx)?;
                Some((snapshot, allowed))
            })
            .collect::<Vec<_>>();
        let limit = self.analysis_limit();
        let active = self.current.clone();
        let optional = self.optional;
        let policy = self.policy.clone();
        cx.background_executor().spawn(async move {
            for repo in repositories {
                for entry in repo.status() {
                    if !entry.status.is_deleted() && !entry.status.is_ignored() {
                        changes.insert(repo.repo_path_to_abs_path(&entry.repo_path));
                    }
                }
            }
            let classify = impact
                .as_ref()
                .map(|impact| impact.model.java_source_impact(&impact.changed));
            for (tree, allowed) in trees {
                let entries = if matches!(scope, Scope::Changes) {
                    itertools::Either::Left(changes.iter().filter_map(|path| {
                        let relative = path.strip_prefix(tree.abs_path().as_ref()).ok()?;
                        let relative = RelPath::new(relative, PathStyle::local()).ok()?;
                        tree.entry_for_path(&relative)
                    }))
                } else {
                    itertools::Either::Right(tree.files(false, 0))
                };
                for (index, entry) in entries.enumerate() {
                    if index % 512 == 511 {
                        futures_lite::future::yield_now().await;
                    }
                    let relative = entry.path.as_std_path();
                    let Some(language) = language_for(relative) else {
                        continue;
                    };
                    if ((java_only || impact.is_some()) && language != "java")
                        || (language == "web" && !optional.0)
                        || (matches!(language, "yaml" | "json" | "docker" | "terraform")
                            && !optional.1)
                    {
                        continue;
                    }
                    let path = tree.absolutize(&entry.path);
                    if let Scope::Directory(dir) = &scope
                        && !path.starts_with(dir)
                    {
                        continue;
                    }
                    let Some(options) = policy.source(tree.id(), &entry.path) else {
                        continue;
                    };
                    if (automatic && options.automatic == Some(false))
                        || !allowed(&ProjectPath {
                            worktree_id: tree.id(),
                            path: entry.path.clone(),
                        })
                    {
                        continue;
                    }
                    if let (Some(classify), Some(impact)) = (&classify, &impact)
                        && (automatic || !impact.changed.contains(&path))
                    {
                        match classify(&path) {
                            JavaSourceImpact::Independent => continue,
                            JavaSourceImpact::Unknown => {
                                files.limitation =
                                    Some(ui::t("Incomplete dependency graph · expanded scope"))
                            }
                            JavaSourceImpact::Affected => {}
                        }
                    }
                    if entry.size > file_limit(options) as u64 {
                        files.omitted += 1;
                        continue;
                    }
                    files.push(path, tree.id(), entry, active.as_deref(), limit);
                }
            }
            files
        })
    }
}

#[derive(Default)]
struct Regions(Vec<Range<PointUtf16>>);

impl Regions {
    fn contains(&self, [row, column, last, end]: [u32; 4]) -> bool {
        let start = PointUtf16::new(row, column);
        let end = PointUtf16::new(last, end);
        let index = self.0.partition_point(|range| range.end <= start);
        self.0.get(index).is_some_and(|range| {
            if start == end {
                range.contains(&start)
            } else {
                start < end && range.start < end
            }
        })
    }

    fn lines(changes: impl IntoIterator<Item = Range<Point>>) -> Self {
        let mut regions = Vec::<Range<PointUtf16>>::new();
        for change in changes {
            let start = PointUtf16::new(change.start.row, 0);
            // Deletions leave no span. Keep the seam line available for follow-up diagnostics.
            let end = change
                .end
                .row
                .saturating_add(u32::from(change.end.column > 0 || change.is_empty()));
            let end = PointUtf16::new(end, 0);
            if let Some(previous) = regions.last_mut()
                && previous.end >= start
            {
                previous.end = previous.end.max(end);
            } else {
                regions.push(start..end);
            }
        }
        Self(regions)
    }
}

impl QualityService {
    pub(super) fn include_fix_recheck(&mut self, path: &Path, cx: &mut App) {
        if self
            .run
            .as_ref()
            .is_some_and(|run| matches!(run.scope, Scope::Visible))
        {
            let Some((visible, regions)) = self.viewport(cx).filter(|(visible, _)| visible == path)
            else {
                return;
            };
            if let Some(run) = &mut self.run {
                run.regions.insert(visible, regions);
            }
        }
        if let Some(run) = &mut self.run {
            run.recheck(path);
        }
    }

    fn viewport(&self, cx: &mut App) -> Option<(PathBuf, Regions)> {
        use editor::ToPoint as _;
        let editor = self.active_editor.as_ref()?.upgrade()?;
        if editor.read(cx).visible_line_count()? <= 0. {
            return None;
        }
        let document = editor.read(cx).buffer().read(cx).as_singleton()?;
        let path = buffer_path(document.read(cx), cx)?;
        if self.current.as_ref() != Some(&path) || self.config(&path, cx).is_none() {
            return None;
        }
        let display = editor.update(cx, |editor, cx| editor.display_snapshot(cx));
        let visible = editor.read(cx).multi_buffer_visible_range(&display, cx);
        let buffer = document.read(cx).as_text_snapshot();
        let map = display.buffer_snapshot();
        let mut cursor = buffer.point_to_point_utf16(visible.start);
        let end = if visible.end == buffer.max_point() {
            PointUtf16::MAX
        } else {
            buffer.point_to_point_utf16(visible.end)
        };
        let mut ranges = Vec::new();
        for fold in display.folds_in_range(visible) {
            let from = buffer.point_to_point_utf16(fold.range.start.to_point(map));
            let to = buffer.point_to_point_utf16(fold.range.end.to_point(map));
            if cursor < from {
                ranges.push(cursor..from.min(end));
            }
            cursor = cursor.max(to);
        }
        if cursor < end {
            ranges.push(cursor..end);
        }
        (!ranges.is_empty()).then_some((path, Regions(ranges)))
    }

    pub(super) async fn project_changes(
        this: &WeakEntity<Self>,
        buffer: &Entity<Buffer>,
        path: &Path,
        stamp: u64,
        source: &Source,
        snapshot: &text::BufferSnapshot,
        cx: &mut gpui::AsyncApp,
    ) -> Result<()> {
        let changes = if source.repository.is_some() {
            let diff = this
                .read_with(cx, |service, _| service.project.clone())?
                .update(cx, |project, cx| {
                    project.open_uncommitted_diff(buffer.clone(), cx)
                })
                .await?;
            let diff = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
            anyhow::ensure!(
                diff.buffer_version() == snapshot.version(),
                ui::t("Analysis target is no longer available")
            );
            if diff.base_text_exists() {
                Some(Regions::lines(diff.hunks(snapshot).map(|hunk| hunk.range)))
            } else {
                None
            }
        } else {
            let saved = buffer.read_with(cx, |buffer, _| buffer.saved_version().clone());
            Some(Regions::lines(
                snapshot.edits_since::<Point>(&saved).map(|edit| edit.new),
            ))
        };
        this.update(cx, |service, cx| {
            anyhow::ensure!(
                stamp == service.sequence
                    && service.active_analysis.as_deref() == Some(path)
                    && service.blocked(cx).is_none()
                    && buffer.read(cx).as_text_snapshot().version() == snapshot.version()
                    && Source::capture(service, path, cx).as_ref() == Some(source),
                ui::t("Analysis target is no longer available")
            );
            let run = service
                .run
                .as_mut()
                .filter(|run| run.checking_changes(path, stamp));
            // A status event can lag behind undo. Only release this worker's
            // claim, since another scan may already have queued the same path.
            if run.is_none() || changes.as_ref().is_some_and(|regions| regions.0.is_empty()) {
                if let Some(run) = run {
                    run.invalidate(path);
                }
                if let Some(fix) = &mut service.tracked_fix
                    && fix.path == path
                    && fix.state == Recheck::Analyzing(stamp)
                {
                    fix.state = Recheck::NoCoverage;
                }
                service.active_analysis = None;
                anyhow::bail!(ui::t("Analysis target is no longer available"));
            }
            if let Some(run) = run {
                if let Some(ranges) = changes {
                    run.regions.insert(path.to_owned(), ranges);
                } else {
                    run.regions.remove(path);
                }
            }
            Ok(())
        })?
    }
}

impl Run {
    pub(super) fn checking_changes(&self, path: &Path, stamp: u64) -> bool {
        matches!(self.scope, Scope::Changes)
            && matches!(self.files.get(path), Some(Progress::Checking { stamp: expected, .. }) if *expected == stamp)
    }

    pub(super) fn shows(&self, path: &Path, range: [u32; 4]) -> bool {
        self.regions
            .get(path)
            .is_none_or(|regions| regions.contains(range))
    }
}

impl Scope {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Visible => ui::t("Visible Range"),
            Self::Changes => ui::t("Changed Lines"),
            Self::Affected => ui::t("Affected Java Files"),
            Self::Current => ui::t("Current File"),
            Self::Open => ui::t("Open Files"),
            Self::Workspace => ui::t("Workspace"),
            Self::Directory(_) => ui::t("Selected File or Folder"),
        }
    }
}

impl Run {
    pub(super) fn description(&self) -> String {
        let label = self.scope.label();
        let state = match self.activity() {
            PanelActivity::Running if self.discovering => ui::t("Finding files…"),
            PanelActivity::Running => ui::t("Analyzing…"),
            PanelActivity::Completed => ui::t("Inspection complete"),
            PanelActivity::Failed => ui::t("Analysis failed"),
            PanelActivity::Stopped => ui::t("Stopped"),
            PanelActivity::Incomplete | PanelActivity::Unknown => {
                self.limitation.unwrap_or(ui::t("Partial analysis"))
            }
            PanelActivity::Idle => ui::t("No eligible files"),
        };
        let mut description = format!("{label} · {state}");
        if !self.discovering {
            let total = self.files.len() + self.omitted;
            if total > 0 {
                let checked = self.reported;
                let coverage = if ui::is_chinese() {
                    format!(" · 已检查 {checked}/{total} 个文件")
                } else {
                    format!(" · {checked}/{total} checked")
                };
                description.push_str(&coverage);
            }
            if self.degraded > 0 {
                description.push_str(&format!(
                    " · {} {}",
                    ui::t("Limited analysis"),
                    self.degraded
                ));
            }
        }
        if let Some(reason) = self.limitation.filter(|reason| *reason != state) {
            description.push_str(" · ");
            description.push_str(reason);
        }
        description
    }
}

pub(super) struct ImpactJob {
    changed: BTreeSet<PathBuf>,
    _task: Task<()>,
}

impl QualityService {
    pub(super) fn invalidate_java_consumers(
        &mut self,
        tree: project::WorktreeId,
        changed: &BTreeSet<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(snapshot) = self
            .project
            .read(cx)
            .java_project(tree)
            .and_then(|state| state.snapshot())
        else {
            return;
        };
        let known = self
            .results
            .keys()
            .chain(self.active_analysis.iter())
            .filter(|path| language_for(path) == Some("java"));
        let invalid = snapshot.affected_java_sources(changed, known);
        for path in invalid {
            self.invalidate(&path, cx);
        }
    }

    pub(super) fn recheck_java_consumers(
        &mut self,
        tree: project::WorktreeId,
        changed: &BTreeSet<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.blocked(cx).is_some() || changed.is_empty() {
            return;
        }
        let project = self.project.read(cx);
        let mut changed = changed.clone();
        if let Some(job) = self.impact_jobs.remove(&tree) {
            changed.extend(job.changed);
        }
        let Some(impact) = Impact::new(project, tree, changed) else {
            return;
        };
        let version = impact.version;
        // Retract affected diagnostics immediately, including files past the
        // next scan's limit. Never use the queue as a list of all consumers.
        self.invalidate_java_consumers(tree, &impact.changed, cx);
        let changed = impact.changed.clone();
        let limit = self.analysis_limit();
        let worker = self.find_files(&Scope::Affected, true, Some(impact), true, cx);
        let task = cx.spawn(async move |this, cx| {
            let files = worker.await;
            this.update(cx, |this, cx| {
                this.impact_jobs.remove(&tree);
                if this.blocked(cx).is_some()
                    || this.project.read(cx).java_semantic_state(tree, None) != version
                {
                    cx.notify();
                    return;
                }
                if files.candidates.is_empty() && files.omitted == 0 {
                    cx.notify();
                    return;
                }
                this.enqueue_discovered(files, limit, false, cx);
            })
            .log_err();
        });
        self.impact_jobs.insert(
            tree,
            ImpactJob {
                changed,
                _task: task,
            },
        );
        cx.notify();
    }

    pub(super) fn enqueue_discovered(
        &mut self,
        files: Discovery,
        limit: usize,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        let selected = files.candidates.len();
        let paths = files
            .candidates
            .into_iter()
            .filter(|candidate| candidate.current(project, cx))
            .map(|candidate| candidate.path)
            .collect::<Vec<_>>();
        let omitted = files.omitted + selected - paths.len();
        if manual && let Some(run) = &mut self.run {
            run.omitted += omitted;
            run.limitation = files.limitation.or(run.limitation);
        }
        self.enqueue_batch(paths, limit, false, manual, cx);
        self.skipped += omitted;
        if !manual && let Some(limitation) = files.limitation {
            self.background_limitation = Some(limitation);
        }
        if !self.running && (omitted > 0 || self.background_limitation.is_some()) {
            self.last_outcome = PanelActivity::Incomplete;
            self.status = self
                .background_limitation
                .unwrap_or(ui::t("Partial analysis"))
                .to_owned();
            cx.notify();
        }
    }

    pub(super) fn reconcile_open(
        &mut self,
        path: &Path,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        if self.blocked(cx).is_some() {
            return;
        }
        if self.active_analysis.as_deref() == Some(path)
            || self.pending.iter().any(|file| file == path)
        {
            return;
        }
        let Some(report) = self.results.get(path).filter(|report| {
            report.source_current(self, path, cx) && !buffer.read(cx).has_conflict()
        }) else {
            self.invalidate(path, cx);
            self.schedule(path.to_owned(), cx);
            return;
        };
        let Some(digest) = report
            .digest
            .filter(|_| !report.unsaved && !buffer.read(cx).is_dirty())
        else {
            self.invalidate(path, cx);
            self.schedule(path.to_owned(), cx);
            return;
        };
        if report.matches(buffer, cx) {
            return;
        }
        // A closed document may be recreated with a new id. Keep the old
        // actions unusable until both the file identity and the text agree.
        let stamp = report.stamp;
        let snapshot = buffer.read(cx).text_snapshot();
        let version = snapshot.version().clone();
        let buffer = buffer.downgrade();
        let path = path.to_owned();
        self.timers.insert(
            path.clone(),
            cx.spawn(async move |this, cx| {
                let identical = cx
                    .background_spawn(async move {
                        let mut context = ring::digest::Context::new(&ring::digest::SHA256);
                        for chunk in snapshot.text_for_range(0..snapshot.len()) {
                            context.update(chunk.as_bytes());
                        }
                        context.finish().as_ref() == digest.as_ref()
                    })
                    .await;
                this.update(cx, |this, cx| {
                    this.timers.remove(&path);
                    let Some(report) = this
                        .results
                        .get(&path)
                        .filter(|report| report.stamp == stamp)
                    else {
                        cx.notify();
                        return;
                    };
                    if identical
                        && let Some(buffer) = buffer.upgrade()
                        && this
                            .tracked
                            .get(&buffer.entity_id())
                            .is_some_and(|(tracked, _)| tracked == &path)
                        && !buffer.read(cx).is_dirty()
                        && !buffer.read(cx).has_conflict()
                        && buffer.read(cx).version() == version
                        && report.source_current(this, &path, cx)
                    {
                        if let Some(file) = this.results.files.get_mut(&path) {
                            file.buffer = Some((buffer.entity_id(), version));
                        }
                    } else {
                        this.invalidate(&path, cx);
                        this.schedule(path, cx);
                    }
                    cx.notify();
                })
                .log_err();
            }),
        );
    }
}

impl QualityService {
    pub(super) fn watch_java_model(&mut self, tree: project::WorktreeId, cx: &App) {
        self.java_models
            .entry(tree)
            .or_insert_with(|| self.project.read(cx).java_semantic_state(tree, None));
    }

    pub(super) fn java_model_changed(&mut self, tree: project::WorktreeId, cx: &mut Context<Self>) {
        // A not-yet-started debounce has no import identity. Keep its deadline
        // and let the worker bind the new model when it actually starts.
        let mut notify = self.impact_jobs.remove(&tree).is_some();
        if let Some(run) = &mut self.run
            && run.impact_tree == Some(tree)
        {
            self.discovery = None;
            run.discovering = false;
            run.limitation = Some(ui::t("Analysis target is no longer available"));
            self.pending.retain(|path| !run.exclusive(path));
            for progress in run.files.values_mut() {
                if matches!(progress, Progress::Failed(_)) {
                    run.failures -= 1;
                    *progress = Progress::Stale;
                }
            }
            for path in run.files.keys().cloned().collect::<Vec<_>>() {
                run.invalidate(&path);
            }
            notify = true;
        }
        let project = self.project.read(cx);
        let affected = self
            .results
            .keys()
            .chain(self.active_analysis.iter())
            .filter(|path| {
                language_for(path) == Some("java")
                    && project
                        .find_worktree(path, cx)
                        .is_some_and(|(worktree, _)| worktree.read(cx).id() == tree)
            })
            .cloned()
            .collect::<BTreeSet<_>>();
        let stopped = self.activity() == PanelActivity::Stopped;
        for path in affected {
            self.invalidate(&path, cx);
            if !stopped && self.tracked.values().any(|(open, _)| open == &path) {
                self.schedule(path, cx);
            }
            notify = true;
        }
        if notify {
            cx.notify();
        }
    }

    pub(super) fn inputs_changed(&mut self, cx: &mut Context<Self>) {
        let outdated = self.run.is_some() || !self.results.is_empty() || self.running;
        self.reconfigure(cx);
        if outdated && self.blocked(cx).is_none() {
            self.last_outcome = PanelActivity::Incomplete;
            self.status = ui::t("Analysis target is no longer available").into();
            cx.notify();
        }
    }

    pub(super) fn on_git(
        &mut self,
        _: Entity<project::git_store::GitStore>,
        event: &project::git_store::GitStoreEvent,
        cx: &mut Context<Self>,
    ) {
        use project::git_store::{GitStoreEvent, RepositoryEvent};
        match event {
            GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::HeadChanged, _)
            | GitStoreEvent::RepositoryAdded
            | GitStoreEvent::RepositoryRemoved(_) => {
                if self.run.is_some()
                    || self.running
                    || !self.results.is_empty()
                    || !self.impact_jobs.is_empty()
                {
                    self.inputs_changed(cx);
                }
            }
            GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::StatusesChanged, _) => {
                if let Some(run) = &mut self.run
                    && matches!(run.scope, Scope::Changes)
                    && !run.stopped
                {
                    run.limitation = Some(ui::t("Git status changed · rerun the inspection"));
                    cx.notify();
                }
            }
            _ => {}
        }
    }
}
