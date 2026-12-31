use super::changelists::RepositoryTarget;
use super::*;
use anyhow::{Result, ensure};
use git::repository::StagedFile;
use project::{
    WorktreeSettings,
    debugger::java::TestState,
    git_store::{LocalRepositoryState, RepositoryState},
    java_project::JavaSemanticState,
    maven::test_run::TestOutcome,
};

const FILE_LIMIT: usize = 128;
const SOURCE_LIMIT: u64 = 4 * 1024 * 1024;

fn stale() -> &'static str {
    ui::t("The staged changes or verification inputs changed. Run commit checks again.")
}

#[derive(Default)]
pub(super) struct Checks {
    pub strict: bool,
    pub last_commit_ok: bool,
    pub(super) outcome: PanelActivity,
    generation: u64,
    pending: Option<Task<()>>,
    report: Option<Arc<Report>>,
    message: Option<&'static str>,
    expanded: bool,
}

impl Checks {
    pub(super) fn activity(&self) -> PanelActivity {
        if self.pending.is_some() {
            PanelActivity::Running
        } else {
            self.outcome
        }
    }

    pub fn reset(&mut self) {
        // Never reuse a request number when switching away and back to the same checkout.
        *self = Self {
            generation: self.generation + 1,
            ..Self::default()
        };
    }

    pub fn invalidate(&mut self) -> bool {
        if self.report.is_none() && self.pending.is_none() {
            return false;
        }
        self.generation += 1;
        self.pending = None;
        self.report = None;
        self.outcome = PanelActivity::Incomplete;
        self.message = Some(stale());
        self.expanded = false;
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Evidence {
    path: ProjectPath,
    semantics: JavaSemanticState,
    source_revision: u64,
    document: Option<(gpui::EntityId, i32)>,
    diagnostics: Option<Vec<(u32, u32, bool)>>,
    related: Option<(String, Vec<Range<u32>>)>,
}

impl Evidence {
    fn visible(project: &project::Project, path: &ProjectPath, cx: &App) -> bool {
        let Some(tree) = project.worktree_for_id(path.worktree_id, cx) else {
            return false;
        };
        let tree = tree.read(cx);
        if !tree.is_local()
            || !tree.is_visible()
            || project.is_shared()
            || project.is_generated_java(&tree.abs_path().join(path.path.as_std_path()))
            || tree.snapshot().is_path_ignored(&path.path)
        {
            return false;
        }
        let allowed = |settings: &WorktreeSettings| {
            !settings.is_path_private(&path.path)
                && !settings.is_path_excluded(&path.path)
                && !settings.is_path_hidden(&path.path)
        };
        allowed(WorktreeSettings::get_global(cx))
            && path.path.ancestors().all(|part| {
                allowed(WorktreeSettings::get(
                    Some(settings::SettingsLocation {
                        worktree_id: path.worktree_id,
                        path: part,
                    }),
                    cx,
                )) && tree.entry_for_path(part).is_none_or(|entry| {
                    !entry.is_external
                        && !entry.is_private
                        && !entry.is_hidden
                        && !entry.is_ignored
                        && !entry.is_fifo
                        && entry.canonical_path.is_none()
                })
            })
    }

    fn capture(panel: &GitPanel, path: ProjectPath, cx: &App) -> Option<Self> {
        let project = panel.project.read(cx);
        if path.path.extension() != Some("java") || !Self::visible(project, &path, cx) {
            return None;
        }
        let semantics = project.java_semantic_state(path.worktree_id, None);
        let store = project.lsp_store().read(cx);
        let document = project.get_open_buffer(&path, cx).and_then(|buffer| {
            let JavaSemanticState::Ready(version) = semantics else {
                return None;
            };
            let text = buffer.read(cx);
            if text.is_dirty() || text.has_conflict() || text.file()?.is_private() {
                return None;
            }
            Some((
                buffer.entity_id(),
                store.current_document_version(text, version.server)?,
            ))
        });
        let diagnostics = document.and_then(|_| store.current_java_commit_diagnostics(&path, cx));
        let related = match project.java_tests() {
            TestState::Finished(result)
                if result.tree == path.worktree_id
                    && result.is_current(project, cx)
                    && result.report.outcome() == TestOutcome::Passed =>
            {
                project.java_verified_test_lines(&path, cx).map(|ranges| {
                    (
                        format!("{} · {}", result.module, result.selectors.join(", ")),
                        ranges,
                    )
                })
            }
            _ => None,
        };
        Some(Self {
            semantics,
            source_revision: project.java_source_revision(path.worktree_id),
            path,
            document,
            diagnostics,
            related,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Default, Debug)]
struct ChangedLines {
    added: u32,
    related: u32,
    errors: Vec<u32>,
    warnings: Vec<u32>,
}

impl ChangedLines {
    fn calculate(
        before: &str,
        after: &str,
        diagnostics: &[(u32, u32, bool)],
        related: &[Range<u32>],
    ) -> Self {
        // Git's working tree can differ from the index, so use only the two
        // pinned blobs to derive the new-side ranges. Deletions have no new row.
        let added = language::line_diff(before, after)
            .into_iter()
            .map(|(_, new)| new)
            .filter(|new| !new.is_empty())
            .collect::<Vec<_>>();
        let mut result = Self::default();
        for range in &added {
            result.added += range.end - range.start;
            result.related += range
                .clone()
                .filter(|row| related.iter().any(|coverage| coverage.contains(row)))
                .count() as u32;
        }
        for &(start, end, error) in diagnostics {
            // JDT reports inclusive rows. Count a multi-line diagnostic only once.
            let first = added.partition_point(|range| range.end <= start);
            if let Some(range) = added.get(first)
                && range.start <= end
                && start <= end
            {
                let rows = if error {
                    &mut result.errors
                } else {
                    &mut result.warnings
                };
                rows.push(start.max(range.start));
            }
        }
        result
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Gap {
    Unsupported,
    OtherLanguage,
    Unavailable,
    Different,
    Partial,
    Unsaved,
    Conflict,
    RenameOnly,
    MissingReport,
    MissingTests,
}

impl Gap {
    fn label(self) -> &'static str {
        match self {
            Self::Unsupported => ui::t("No reviewable Java additions"),
            Self::OtherLanguage => ui::t("Only staged Java sources are checked"),
            Self::Unavailable => ui::t("Staged source unavailable"),
            Self::Different => ui::t("The working copy differs from the index"),
            Self::Partial => ui::t("Partially staged · working changes excluded"),
            Self::Unsaved => ui::t("The editor differs from the staged version"),
            Self::Conflict => ui::t("Unresolved conflicts"),
            Self::RenameOnly => ui::t("Renamed without content changes"),
            Self::MissingReport => ui::t("No current diagnostic report"),
            Self::MissingTests => ui::t("Related tests do not verify all staged additions"),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Review {
    evidence: Option<Evidence>,
    lines: ChangedLines,
    gap: Option<Gap>,
}

impl Review {
    fn incomplete(reason: Gap) -> Self {
        Self {
            evidence: None,
            lines: ChangedLines::default(),
            gap: Some(reason),
        }
    }

    fn verified(&self) -> bool {
        self.gap.is_none()
            && self.evidence.is_some()
            && self.lines.added > 0
            && self.lines.errors.is_empty()
            && self.lines.warnings.is_empty()
            && self.lines.added == self.lines.related
    }
}

#[derive(PartialEq, Eq)]
struct Report {
    index: Vec<StagedFile>,
    reviews: Vec<Review>,
    unstaged: usize,
    dirty: usize,
    whitespace_ok: bool,
}

fn unsaved(panel: &GitPanel, repository: &Repository, cx: &App) -> usize {
    panel
        .project
        .read(cx)
        .dirty_buffers(cx)
        .filter(|path| repository.project_path_to_repo_path(path, cx).is_some())
        .count()
}

impl Report {
    fn verified(&self) -> bool {
        !self.index.is_empty()
            && self.index.len() == self.reviews.len()
            && self.whitespace_ok
            && self.unstaged == 0
            && self.dirty == 0
            && self.reviews.iter().all(Review::verified)
    }

    fn current(&self, panel: &GitPanel, cx: &App) -> bool {
        let Some(repository) = &panel.active_repository else {
            return false;
        };
        self.dirty == unsaved(panel, repository.read(cx), cx)
            && self
                .reviews
                .iter()
                .filter_map(|row| row.evidence.as_ref())
                .all(|evidence| {
                    Evidence::capture(panel, evidence.path.clone(), cx).as_ref() == Some(evidence)
                })
    }
}

fn validate(panel: &GitPanel, target: &RepositoryTarget, generation: u64, cx: &App) -> Result<()> {
    target.validate_repository(panel, cx)?;
    ensure!(
        panel.commit_checks.generation == generation
            && panel.commit_editor_repository == Some(target.repository.entity_id())
            && !panel.project.read(cx).is_shared(),
        stale()
    );
    Ok(())
}

fn staging_gap(status: Option<FileStatus>) -> Option<Gap> {
    let Some(status) = status else {
        return Some(Gap::Different);
    };
    if status.is_conflicted() {
        Some(Gap::Conflict)
    } else if status.staging().is_fully_staged() {
        None
    } else if status.staging().has_staged() {
        Some(Gap::Partial)
    } else {
        Some(Gap::Different)
    }
}

async fn review_file(
    panel: &WeakEntity<GitPanel>,
    target: &RepositoryTarget,
    generation: u64,
    local: &LocalRepositoryState,
    file: &StagedFile,
    gap: Option<Gap>,
    cx: &AsyncApp,
) -> Result<Review> {
    let path = panel.read_with(cx, |panel, cx| -> Result<_> {
        validate(panel, target, generation, cx)?;
        let repo = target.repository.read(cx);
        let project = panel.project.read(cx);
        let visible = |path: &RepoPath| {
            repo.repo_path_to_project_path(path, cx)
                .filter(|path| Evidence::visible(project, path, cx))
        };
        let Some(target_path) = visible(&file.path) else {
            return Ok(None);
        };
        // A moved file also reads a blob from its old path. Check both
        // workspace boundaries before exposing either name or version.
        if let Some(old) = &file.renamed_from
            && visible(old).is_none_or(|path| path.worktree_id != target_path.worktree_id)
        {
            return Ok(None);
        }
        Ok(Some(target_path))
    })??;
    let Some(path) = path else {
        return Ok(Review::incomplete(Gap::Unavailable));
    };
    if let Some(gap) = gap {
        return Ok(Review::incomplete(gap));
    }
    if file.renamed_from.is_some() && file.versions().0 == file.versions().1 {
        return Ok(Review::incomplete(Gap::RenameOnly));
    }
    if file.path.extension() != Some("java")
        || file
            .renamed_from
            .as_ref()
            .is_some_and(|old| old.extension() != Some("java"))
    {
        return Ok(Review::incomplete(Gap::OtherLanguage));
    }
    if !file.has_text_candidate() {
        return Ok(Review::incomplete(Gap::Unsupported));
    }
    let input = panel.read_with(cx, |panel, cx| -> Result<_> {
        let repo = target.repository.read(cx);
        let absolute = repo.repo_path_to_abs_path(&file.path);
        let Some(evidence) = Evidence::capture(panel, path.clone(), cx) else {
            return Ok(None);
        };
        let document = panel
            .project
            .read(cx)
            .get_open_buffer(&path, cx)
            .map(|buffer| {
                let buffer = buffer.read(cx);
                (!buffer.is_dirty()
                    && !buffer.has_conflict()
                    && buffer.len() as u64 <= SOURCE_LIMIT)
                    .then(|| buffer.text_snapshot())
            });
        Ok(Some((evidence, absolute, document)))
    })??;
    let Some((evidence, absolute, document)) = input else {
        return Ok(Review::incomplete(Gap::Unavailable));
    };
    if matches!(document, Some(None)) {
        return Ok(Review::incomplete(Gap::Unsaved));
    }
    let valid = local.fs.metadata(&absolute).await?.is_some_and(|meta| {
        !meta.is_dir && !meta.is_symlink && !meta.is_fifo && meta.len <= SOURCE_LIMIT
    });
    if !valid || local.fs.canonicalize(&absolute).await? != absolute {
        return Ok(Review::incomplete(Gap::Unavailable));
    }
    let Ok((before, after)) = local.backend.staged_text(file.clone()).await else {
        return Ok(Review::incomplete(Gap::Unavailable));
    };
    let working = local.fs.load(&absolute).await?;
    let document = document.flatten();
    Ok(cx
        .background_spawn(async move {
            if working
                .strip_prefix('\u{feff}')
                .unwrap_or(&working)
                .replace("\r\n", "\n")
                != after.as_ref()
            {
                return Review::incomplete(Gap::Different);
            }
            if document.is_some_and(|document| document.text() != after.as_ref()) {
                return Review::incomplete(Gap::Unsaved);
            }
            let related = evidence
                .related
                .as_ref()
                .map(|(_, ranges)| ranges.as_slice())
                .unwrap_or_default();
            let lines = ChangedLines::calculate(
                &before,
                &after,
                evidence.diagnostics.as_deref().unwrap_or_default(),
                related,
            );
            let gap = if lines.added == 0 {
                Some(Gap::Unsupported)
            } else if evidence.diagnostics.is_none() {
                Some(Gap::MissingReport)
            } else if lines.related != lines.added {
                Some(Gap::MissingTests)
            } else {
                None
            };
            Review {
                evidence: Some(evidence),
                lines,
                gap,
            }
        })
        .await)
}

async fn inspect(
    panel: &WeakEntity<GitPanel>,
    target: &RepositoryTarget,
    generation: u64,
    local: &LocalRepositoryState,
    cx: &AsyncApp,
) -> Result<Report> {
    target.validate_backend(local).await?;
    let index = local.backend.staged_files().await?;
    let status = local.backend.staged_status().await?;
    let dirty = panel.read_with(cx, |panel, cx| {
        validate(panel, target, generation, cx)?;
        anyhow::Ok(unsaved(panel, target.repository.read(cx), cx))
    })??;
    let entries = status.entries.iter().cloned().collect::<BTreeMap<_, _>>();
    let unstaged = entries
        .values()
        .filter(|status| status.is_conflicted() || status.staging().has_unstaged())
        .count();
    let mut reviews = Vec::new();
    for file in index.iter().take(FILE_LIMIT) {
        reviews.push(
            review_file(
                panel,
                target,
                generation,
                local,
                file,
                staging_gap(entries.get(&file.path).copied()).or_else(|| {
                    file.renamed_from
                        .as_ref()
                        .and_then(|old| staging_gap(entries.get(old).copied()))
                }),
                cx,
            )
            .await?,
        );
    }
    let whitespace_ok = local.backend.check_staged_changes().await.is_ok();
    // Check both snapshots again inside the repository queue. An external Git
    // client can replace blobs without changing the path list or status codes.
    target.validate_backend(local).await?;
    ensure!(
        status.entries == local.backend.staged_status().await?.entries
            && index == local.backend.staged_files().await?,
        stale()
    );
    let report = Report {
        index,
        reviews,
        unstaged,
        dirty,
        whitespace_ok,
    };
    panel.read_with(cx, |panel, cx| {
        validate(panel, target, generation, cx)?;
        ensure!(report.current(panel, cx), stale());
        anyhow::Ok(())
    })??;
    Ok(report)
}

pub(super) struct StrictGuard {
    generation: u64,
    report: Option<Arc<Report>>,
    draft: Entity<Buffer>,
    draft_snapshot: language::BufferSnapshot,
}

impl StrictGuard {
    pub fn capture(panel: &GitPanel, cx: &App) -> Option<Self> {
        if !panel.commit_checks.strict {
            return None;
        }
        let draft = panel.commit_message_buffer(cx);
        Some(Self {
            generation: panel.commit_checks.generation,
            report: panel.commit_checks.report.clone(),
            draft_snapshot: draft.read(cx).snapshot(),
            draft,
        })
    }

    pub fn current(&self, panel: &GitPanel, cx: &App) -> bool {
        panel.commit_checks.strict
            && self.generation == panel.commit_checks.generation
            && panel.commit_message_buffer(cx) == self.draft
            && self.draft_snapshot.version() == &self.draft.read(cx).version()
            && self.report.as_ref().is_some_and(|report| {
                panel
                    .commit_checks
                    .report
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(report, active))
                    && report.verified()
                    && report.current(panel, cx)
            })
    }

    pub async fn verify(
        &self,
        panel: &WeakEntity<GitPanel>,
        target: &RepositoryTarget,
        local: &LocalRepositoryState,
        cx: &AsyncApp,
    ) -> Result<()> {
        ensure!(
            panel.read_with(cx, |panel, cx| self.current(panel, cx))?,
            stale()
        );
        let actual = inspect(panel, target, self.generation, local, cx).await?;
        ensure!(
            actual.verified() && self.report.as_deref() == Some(&actual),
            stale()
        );
        ensure!(
            panel.read_with(cx, |panel, cx| self.current(panel, cx))?,
            stale()
        );
        Ok(())
    }
}

impl GitPanel {
    pub(super) fn watch_checks(project: &Entity<Project>, cx: &mut Context<Self>) {
        cx.subscribe(project, |panel, _, event: &project::Event, cx| {
            if panel.commit_checks.report.is_none() && panel.commit_checks.pending.is_none() {
                return;
            }
            let invalidate = match event {
                project::Event::RemoteIdChanged(_)
                | project::Event::Closed
                | project::Event::LanguageServerRemoved(_)
                | project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreePathsChanged { .. } => true,
                project::Event::WorktreeUpdatedEntries(_, entries) => entries
                    .iter()
                    .any(|(_, _, kind)| *kind != project::PathChange::Loaded),
                project::Event::BufferEdited { buffer_id, .. } => panel
                    .project
                    .read(cx)
                    .buffer_store()
                    .read(cx)
                    .get(*buffer_id)
                    .is_some_and(|buffer| buffer.read(cx).file().is_some()),
                project::Event::DiagnosticsUpdated { paths, .. } => {
                    panel.commit_checks.report.as_ref().is_some_and(|report| {
                        report
                            .reviews
                            .iter()
                            .filter_map(|file| file.evidence.as_ref())
                            .any(|input| paths.contains(&input.path))
                    })
                }
                _ => false,
            };
            if invalidate {
                panel.invalidate_checks(cx);
            }
        })
        .detach();
        cx.observe(project, |panel, _, cx| {
            if panel
                .commit_checks
                .report
                .as_ref()
                .is_some_and(|report| !report.current(panel, cx))
            {
                panel.invalidate_checks(cx);
            }
        })
        .detach();
        cx.observe_global::<SettingsStore>(|panel, cx| panel.invalidate_checks(cx))
            .detach();
    }

    pub(super) fn invalidate_checks(&mut self, cx: &mut Context<Self>) {
        if self.commit_checks.invalidate() {
            cx.notify();
        }
    }

    pub(crate) fn checked_commit_finished(&self) -> Option<bool> {
        self.pending_commit
            .is_none()
            .then_some(self.commit_checks.last_commit_ok)
    }

    pub(crate) fn strict_commit_checks(&self) -> bool {
        self.commit_checks.strict
    }

    pub(super) fn checks_blocker(&self, cx: &App) -> Option<&'static str> {
        if !self.commit_checks.strict {
            return None;
        }
        if !self.can_check_staged_changes(cx) || self.project.read(cx).is_shared() {
            return Some(ui::t(
                "Requires a trusted local repository with write access.",
            ));
        }
        if !self.has_staged_changes() {
            return Some(ui::t("Stage files before running strict commit checks."));
        }
        if self.commit_checks.pending.is_some() {
            return Some(ui::t("Running commit checks…"));
        }
        let Some(report) = self.commit_checks.report.as_ref() else {
            return Some(ui::t("Run commit checks before committing."));
        };
        if !report.verified() || !report.current(self, cx) {
            return Some(ui::t(
                "Resolve issues and verify all staged changes before committing.",
            ));
        }
        None
    }

    /// Only completed reports can distinguish a rejected snapshot from a pending check.
    pub fn staged_changes_verified(&self, cx: &App) -> Option<bool> {
        let report = self.commit_checks.report.as_ref()?;
        report.current(self, cx).then(|| report.verified())
    }

    pub fn run_commit_checks(&mut self, cx: &mut Context<Self>) {
        if self.pending_commit.is_some() || self.commit_checks.pending.is_some() {
            return;
        }
        self.commit_checks.invalidate();
        if !self.can_check_staged_changes(cx) || self.project.read(cx).is_shared() {
            self.commit_checks.outcome = PanelActivity::Incomplete;
            self.commit_checks.message = Some(ui::t(
                "Requires a trusted local repository with write access.",
            ));
            cx.notify();
            return;
        }
        let Some(target) = RepositoryTarget::capture(self, cx) else {
            return;
        };
        self.commit_checks.generation += 1;
        self.commit_checks.message = None;
        let generation = self.commit_checks.generation;
        let panel = cx.weak_entity();
        let job = target.repository.clone().update(cx, |repository, _| {
            repository.send_job("review_staged_changes", None, move |state, cx| async move {
                let RepositoryState::Local(local) = state else {
                    anyhow::bail!(stale())
                };
                inspect(&panel, &target, generation, &local, &cx).await
            })
        });
        self.commit_checks.pending = Some(cx.spawn(async move |panel, cx| {
            let result = job.await;
            panel
                .update(cx, |panel, cx| {
                    if panel.commit_checks.generation != generation {
                        return;
                    }
                    panel.commit_checks.pending = None;
                    match result {
                        Ok(Ok(report)) if report.current(panel, cx) => {
                            panel.commit_checks.outcome = report.outcome();
                            panel.commit_checks.expanded = !report.verified();
                            panel.commit_checks.report = Some(Arc::new(report));
                        }
                        Ok(Ok(_)) => {
                            panel.commit_checks.outcome = PanelActivity::Incomplete;
                            panel.commit_checks.message = Some(stale());
                        }
                        _ => {
                            panel.commit_checks.outcome = PanelActivity::Failed;
                            panel.commit_checks.message =
                                Some(ui::t("Could not verify the staged changes"))
                        }
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }

    pub(crate) fn checks_menu(
        &self,
        cx: &App,
    ) -> impl Fn(ContextMenu, WeakEntity<Self>) -> ContextMenu + use<> {
        // The menu handle can be opened while the panel is being updated. Capture
        // display state now and validate the actual target again when invoked.
        let running = self.pending_commit.is_some() || self.commit_checks.pending.is_some();
        let permitted = self.can_check_staged_changes(cx) && !self.project.read(cx).is_shared();
        let strict = self.commit_checks.strict;
        move |menu, owner| {
            let run = ContextMenuEntry::new(ui::t("Run Commit Checks"))
                .icon(IconName::ListTodo)
                .disabled(running || !permitted)
                .handler({
                    let owner = owner.clone();
                    move |_, cx| {
                        owner
                            .update(cx, |panel, cx| panel.run_commit_checks(cx))
                            .log_err();
                    }
                });
            let require = ContextMenuEntry::new(ui::t("Require Verified Staged Changes"))
                .toggleable(IconPosition::Start, strict)
                .disabled(running || !permitted && !strict)
                .documentation_aside(DocumentationSide::Left, |_| {
                    let description = ui::t(
                        "Require clean staged lines, current Java diagnostics and passing related tests.",
                    );
                    Label::new(description).into_any_element()
                })
                .handler(move |_, cx| {
                    owner.update(cx, |panel, cx| {
                        if panel.pending_commit.is_some() || panel.commit_checks.pending.is_some() {
                            return;
                        }
                        if panel.commit_checks.strict {
                            panel.commit_checks.strict = false;
                        } else if panel.can_check_staged_changes(cx) && !panel.project.read(cx).is_shared() {
                            panel.commit_checks.strict = true;
                            panel.run_commit_checks(cx);
                        }
                        cx.notify();
                    }).log_err();
                });
            menu.item(run).item(require)
        }
    }
}

impl Report {
    fn outcome(&self) -> PanelActivity {
        if !self.whitespace_ok
            || self
                .reviews
                .iter()
                .any(|check| !check.lines.errors.is_empty() || !check.lines.warnings.is_empty())
        {
            PanelActivity::Failed
        } else if self.verified() {
            PanelActivity::Completed
        } else {
            PanelActivity::Incomplete
        }
    }

    fn status(&self) -> (&'static str, Color) {
        if self.index.is_empty() {
            return (ui::t("Nothing staged"), Color::Muted);
        }
        match self.outcome() {
            PanelActivity::Failed => (ui::t("Commit checks found issues"), Color::Error),
            PanelActivity::Completed => (ui::t("Staged changes verified"), Color::Success),
            _ => (ui::t("Staged changes not fully verified"), Color::Warning),
        }
    }

    fn details(&self, generation: u64, cx: &Context<GitPanel>) -> AnyElement {
        let mut rows = v_flex()
            .id("commit-check-details")
            .w_full()
            .min_w_0()
            .max_h(rems(10.))
            .px_1p5()
            .py_1()
            .gap_1()
            .overflow_y_scroll();
        if !self.whitespace_ok {
            rows = rows.child(check_label(
                ui::t("Staged changes check failed. Review whitespace and conflict markers."),
                Color::Error,
            ));
        }
        if self.index.len() != self.reviews.len() {
            rows = rows.child(check_label(
                ui::t("Too many staged files for a complete check"),
                Color::Warning,
            ));
        }
        if self.unstaged > 0 || self.dirty > 0 {
            let counts = ui::t("{} unstaged · {} unsaved")
                .replacen("{}", &self.unstaged.to_string(), 1)
                .replacen("{}", &self.dirty.to_string(), 1);
            rows = rows.child(check_label(counts, Color::Warning));
        }
        let mut findings = self
            .index
            .iter()
            .zip(&self.reviews)
            .enumerate()
            .collect::<Vec<_>>();
        // In a short tool window, show actionable and version-specific findings
        // before routine notices for files outside the Java checks.
        findings.sort_by_key(|(_, (_, review))| {
            if !review.lines.errors.is_empty() || !review.lines.warnings.is_empty() {
                return 0;
            }
            match review.gap {
                Some(Gap::Conflict | Gap::Partial | Gap::Unsaved | Gap::Different) => 1,
                Some(Gap::MissingReport | Gap::MissingTests | Gap::Unavailable) => 2,
                Some(Gap::RenameOnly) => 3,
                Some(Gap::OtherLanguage | Gap::Unsupported) => 4,
                None => 5,
            }
        });
        for (index, (file, review)) in findings {
            let first = review
                .lines
                .errors
                .first()
                .or_else(|| review.lines.warnings.first())
                .copied();
            let visible = review.gap != Some(Gap::Unavailable);
            let label = if visible {
                let path = file.path.as_unix_str();
                let mut label = if let Some(old) = &file.renamed_from {
                    format!("{} → {path}", old.as_unix_str())
                } else {
                    path.to_owned()
                };
                if let Some(line) = first {
                    label.push_str(&format!(":{}", u64::from(line) + 1));
                }
                label.replace(['\r', '\n'], " ")
            } else {
                format!("{} {}", ui::t("File"), index + 1)
            };
            let color = if first.is_some() {
                Color::Error
            } else if review.verified() {
                Color::Success
            } else {
                Color::Warning
            };
            let mut item = v_flex()
                .id(("commit-check-file", index))
                .w_full()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_1()
                        .w_full()
                        .min_w_0()
                        .child(
                            Icon::new(if review.verified() {
                                IconName::Check
                            } else {
                                IconName::Warning
                            })
                            .size(IconSize::XSmall)
                            .color(color),
                        )
                        .child(check_label(label.clone(), Color::Default).truncate_middle()),
                );
            let mut tooltip = vec![label];
            if visible {
                let (head, staged) = file.versions();
                let base = head.map_or_else(
                    || ui::t("New file").to_owned(),
                    |oid| format!("HEAD {}", oid.display_short()),
                );
                let target = staged.map_or_else(
                    || ui::t("Deleted").to_owned(),
                    |oid| format!("{} {}", ui::t("Staged"), oid.display_short()),
                );
                let versions = format!("{base} → {target}");
                if head != staged {
                    item = item.child(check_label(versions, Color::Muted).truncate_middle());
                }
                if let Some(head) = head {
                    tooltip.push(format!("HEAD · {head}"));
                }
                if let Some(staged) = staged {
                    tooltip.push(format!("{} · {staged}", ui::t("Staged")));
                }
            }
            if let Some(gap) = review.gap {
                item = item.child(check_label(gap.label(), Color::Muted));
                tooltip.push(gap.label().to_string());
            }
            if let Some(evidence) = &review.evidence {
                if evidence.diagnostics.is_some() {
                    if let Some((_, version)) = evidence.document {
                        tooltip.push(
                            ui::t("Diagnostic document version {}")
                                .replace("{}", &version.to_string()),
                        );
                    }
                    let diagnostics = ui::t("{} errors · {} warnings on added lines")
                        .replacen("{}", &review.lines.errors.len().to_string(), 1)
                        .replacen("{}", &review.lines.warnings.len().to_string(), 1);
                    tooltip.push(diagnostics.clone());
                    item = item.child(check_label(
                        diagnostics,
                        if first.is_some() {
                            Color::Error
                        } else {
                            Color::Muted
                        },
                    ));
                }
                if let Some((selector, _)) = &evidence.related {
                    let related = format!(
                        "{}  {} / {} · {selector}",
                        ui::t("Static test links"),
                        review.lines.related,
                        review.lines.added
                    );
                    tooltip.push(related.clone());
                    item = item.child(check_label(related, Color::Muted).truncate());
                }
                if let Some(line) = first {
                    let path = evidence.path.clone();
                    item = item
                        .cursor_pointer()
                        .role(gpui::Role::Button)
                        .aria_label(ui::t("Jump to Source"))
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            if generation != panel.commit_checks.generation {
                                return;
                            }
                            panel.open_check_finding(path.clone(), line, window, cx);
                        }));
                }
            }
            rows = rows.child(item.tooltip(Tooltip::text(tooltip.join("\n"))));
        }
        rows.into_any_element()
    }
}

fn check_label(text: impl Into<SharedString>, color: Color) -> Label {
    Label::new(text).size(LabelSize::Small).color(color)
}

impl GitPanel {
    fn open_check_finding(
        &mut self,
        path: ProjectPath,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .commit_checks
            .report
            .as_ref()
            .is_some_and(|report| report.current(self, cx))
        {
            self.invalidate_checks(cx);
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let generation = self.commit_checks.generation;
        let request = self
            .project
            .update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        cx.spawn_in(window, async move |panel, cx| {
            let buffer = request.await?;
            panel.update_in(cx, |panel, window, cx| {
                if generation != panel.commit_checks.generation
                    || !panel
                        .commit_checks
                        .report
                        .as_ref()
                        .is_some_and(|report| report.current(panel, cx))
                    || !project::symbol_index::can_inspect_source(
                        panel.project.read(cx),
                        &path,
                        false,
                        cx,
                    )
                    || panel.project.read(cx).get_open_buffer(&path, cx).as_ref() != Some(&buffer)
                    || line > buffer.read(cx).max_point().row
                {
                    return;
                }
                let editor = workspace.update(cx, |workspace, cx| {
                    workspace.open_project_item::<Editor>(
                        None, buffer, true, true, true, false, window, cx,
                    )
                });
                editor.update(cx, |editor, cx| {
                    let position = language::Point::new(line, 0);
                    editor.change_selections(
                        editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()),
                        window,
                        cx,
                        |selections| selections.select_ranges([position..position]),
                    );
                });
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn render_commit_checks(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let checks = &self.commit_checks;
        let pending = checks.pending.is_some();
        let generation = checks.generation;
        let (status, color) = if pending {
            (ui::t("Running commit checks…"), Color::Muted)
        } else if let Some(message) = checks.message {
            (message, Color::Warning)
        } else if let Some(report) = &checks.report {
            report.status()
        } else if checks.strict {
            (
                ui::t("Run commit checks before committing."),
                Color::Warning,
            )
        } else {
            return None;
        };
        let label = if checks.strict {
            format!("{} · {status}", ui::t("Strict"))
        } else {
            status.to_owned()
        };
        let action = if pending {
            ui::t("Cancel")
        } else {
            ui::t("Run Commit Checks")
        };
        let bar = h_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .px_1()
            .h_7()
            .flex_none()
            .child(
                h_flex()
                    .id("commit-check-status")
                    .debug_selector(|| "commit-check-status".into())
                    .role(gpui::Role::Button)
                    .aria_label(label.clone())
                    .aria_expanded(checks.expanded)
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .cursor_pointer()
                    .tooltip(Tooltip::text(label.clone()))
                    .child(
                        Icon::new(if checks.expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(check_label(label, color).truncate())
                    .on_click(cx.listener(|panel, _, _, cx| {
                        if panel.commit_checks.report.is_some() {
                            panel.commit_checks.expanded = !panel.commit_checks.expanded;
                            cx.notify();
                        } else if panel.commit_checks.pending.is_none() {
                            panel.run_commit_checks(cx);
                        }
                    })),
            )
            .child(
                IconButton::new(
                    "rerun-commit-checks",
                    if pending {
                        IconName::Stop
                    } else {
                        IconName::RotateCw
                    },
                )
                .aria_label(action)
                .tooltip(Tooltip::text(action))
                .icon_size(IconSize::Small)
                .disabled(self.pending_commit.is_some())
                .on_click(cx.listener(move |panel, _, _, cx| {
                    if generation != panel.commit_checks.generation
                        || panel.pending_commit.is_some()
                    {
                        return;
                    }
                    if pending {
                        if panel.commit_checks.pending.is_some() {
                            panel.invalidate_checks(cx);
                            panel.commit_checks.outcome = PanelActivity::Stopped;
                            panel.commit_checks.message = Some(ui::t("Cancelled"));
                        }
                    } else {
                        panel.run_commit_checks(cx);
                    }
                })),
            );
        Some(
            v_flex()
                .w_full()
                .min_w_0()
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(bar)
                .when(checks.expanded, |block| {
                    block.when_some(checks.report.as_ref(), |block, report| {
                        block.child(report.details(checks.generation, cx))
                    })
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_checks_only_count_diagnostics_on_the_added_side_of_each_hunk() {
        let before = "same\nold call\nunchanged\nkeep\nremoved\nend\n";
        let after = "same\nnew call\nunchanged\nkeep\nend\nnew test\n";
        let evidence = ChangedLines::calculate(
            before,
            after,
            &[
                (0, 0, true),
                (1, 1, true),
                (2, 2, false),
                (3, 5, false),
                (6, 7, true),
            ],
            &[1..3, 1..2],
        );
        assert_eq!(evidence.added, 2);
        assert_eq!(
            evidence.related, 1,
            "overlapping declarations cannot double-count a line"
        );
        assert_eq!(evidence.errors, [1]);
        assert_eq!(evidence.warnings, [5]);
        let deletion =
            ChangedLines::calculate("removed\nkept\n", "kept\n", &[(0, 1, true)], &[0..2]);
        assert_eq!(deletion, ChangedLines::default());
    }

    #[test]
    fn commit_checks_keep_partial_staging_distinct_from_conflicts_and_unavailable_versions() {
        use git::status::{StatusCode, TrackedStatus, UnmergedStatus, UnmergedStatusCode};
        let status = FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Added,
            worktree_status: StatusCode::Modified,
        });
        assert_eq!(staging_gap(Some(status)), Some(Gap::Partial));
        assert_eq!(
            staging_gap(Some(FileStatus::index(StatusCode::Deleted))),
            None
        );
        assert_eq!(
            staging_gap(Some(FileStatus::worktree(StatusCode::Modified))),
            Some(Gap::Different)
        );
        assert_eq!(staging_gap(None), Some(Gap::Different));
        assert_eq!(
            staging_gap(Some(FileStatus::Unmerged(UnmergedStatus {
                first_head: UnmergedStatusCode::Updated,
                second_head: UnmergedStatusCode::Updated,
            }))),
            Some(Gap::Conflict)
        );
        for reason in [Gap::Partial, Gap::Unsaved, Gap::Conflict, Gap::RenameOnly] {
            assert!(!Review::incomplete(reason).verified());
        }
    }

    #[test]
    fn commit_checks_keep_multiline_findings_single_and_test_links_bounded() {
        let old = "first\nkept\nlast\n";
        let new = "one\nkept\ntwo\n";
        let report = ChangedLines::calculate(old, new, &[(0, 2, true)], &[0..1, 2..3]);
        assert_eq!(report.errors, [0]);
        assert_eq!(report.added, 2);
        assert_eq!(report.related, 2);
        let shifted = ChangedLines::calculate(old, new, &[], &[1..2]);
        assert_eq!(shifted.related, 0);
        for gap in [
            Gap::Different,
            Gap::MissingReport,
            Gap::MissingTests,
            Gap::Unsupported,
            Gap::Unavailable,
        ] {
            assert!(!Review::incomplete(gap).verified());
        }
    }
}
