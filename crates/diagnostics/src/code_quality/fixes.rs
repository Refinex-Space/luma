use super::agent::Intent;
use super::*;
use anyhow::ensure;
use editor::{CodeActionProvider, MultiBufferOffset, SelectionEffects, scroll::Autoscroll};
use gpui::TaskExt as _;
use project::{CodeAction, LspAction, ProjectTransaction};
use std::{ops::Range, sync::Arc};
use text::{Bias, PointUtf16, Unclipped};

mod preview;

#[cfg(test)]
mod tests;

#[derive(serde::Serialize, Deserialize)]
enum IssueAction {
    Fix {
        stamp: u64,
        index: usize,
        fix: usize,
        origin: u64,
    },
    Draft {
        stamp: u64,
        index: usize,
        intent: Intent,
    },
}

pub(super) struct Provider(pub WeakEntity<QualityService>);

pub(super) fn offsets(
    snapshot: &text::BufferSnapshot,
    [row, column, end_row, end_column]: [u32; 4],
) -> Option<Range<usize>> {
    let start = PointUtf16::new(row, column);
    let end = PointUtf16::new(end_row, end_column);
    if start > end
        || snapshot.clip_point_utf16(Unclipped(start), Bias::Left) != start
        || snapshot.clip_point_utf16(Unclipped(end), Bias::Left) != end
    {
        return None;
    }
    Some(snapshot.point_utf16_to_offset(start)..snapshot.point_utf16_to_offset(end))
}

impl CodeActionProvider for Provider {
    fn id(&self) -> Arc<str> {
        "luma-code-quality".into()
    }
    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let mut actions = Vec::new();
        if let Some(service) = self.0.upgrade()
            && let service = service.read(cx)
            && service.blocked(cx).is_none()
            && !buffer.read(cx).read_only()
            && let Some(path) = buffer_path(buffer.read(cx), cx)
            && let Some(result) = service.results.get(&path)
            && result.matches(buffer, cx)
        {
            let snapshot = buffer.read(cx).as_text_snapshot();
            let first = snapshot
                .offset_to_point(snapshot.offset_for_anchor(&range.start))
                .row;
            let last = snapshot
                .offset_to_point(snapshot.offset_for_anchor(&range.end))
                .row;
            for (index, issue) in result.issues.iter().enumerate() {
                if issue.range[2] < first || issue.range[0] > last {
                    continue;
                }
                let fixes = if !issue.fixes.is_empty()
                    && service
                        .fix_target(&path, result.stamp, index, 0, cx)
                        .and_then(|target| target.document(service, &path, cx))
                        .is_ok()
                {
                    issue.fixes.as_slice()
                } else {
                    &[]
                };
                for (fix_index, fix) in fixes.iter().enumerate() {
                    let action = lsp::CodeAction {
                        title: format!("Sonar · {} · {}", issue.rule, fix.message),
                        kind: Some(lsp::CodeActionKind::QUICKFIX),
                        data: Some(serde_json::json!(IssueAction::Fix {
                            stamp: result.stamp,
                            index,
                            fix: fix_index,
                            origin: origin(service, buffer, &path, issue, fix_index)
                        })),
                        ..Default::default()
                    };
                    actions.push(CodeAction {
                        server_id: service.server,
                        range: range.clone(),
                        lsp_action: LspAction::Action(Box::new(action)),
                        resolved: true,
                    });
                }
                if service.agent_available(&path, cx) {
                    for intent in [Intent::Explain, Intent::Fix] {
                        let action = lsp::CodeAction {
                            title: format!("{} · {}", intent.label(), issue.rule),
                            data: Some(serde_json::json!(IssueAction::Draft {
                                stamp: result.stamp,
                                index,
                                intent
                            })),
                            ..Default::default()
                        };
                        actions.push(CodeAction {
                            server_id: service.server,
                            range: range.clone(),
                            lsp_action: LspAction::Action(Box::new(action)),
                            resolved: true,
                        });
                    }
                }
            }
        }
        Task::ready(Ok(actions))
    }

    fn apply_code_action(
        &self,
        buffer: Entity<Buffer>,
        action: CodeAction,
        _: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        let result = self.0.update(cx, |service, cx| {
            let server = action.server_id;
            let LspAction::Action(action) = action.lsp_action else {
                anyhow::bail!("Unexpected Code Quality action")
            };
            match serde_json::from_value(action.data.context("Missing issue identifier")?)? {
                IssueAction::Fix {
                    stamp,
                    index,
                    fix,
                    origin,
                } => {
                    let path =
                        buffer_path(buffer.read(cx), cx).context(ui::t("Document unavailable"))?;
                    let plan = service.prepare_fix(path, stamp, index, fix, cx)?;
                    ensure!(
                        server == service.server && plan.buffer == buffer && plan.origin == origin,
                        ui::t("Fix no longer available")
                    );
                    let (sender, receiver) = smol::channel::bounded(1);
                    preview::show(plan, Some(sender), window, cx);
                    // The editor uses the transaction ID to restore selections on undo.
                    // Dismissing the dialog drops its sender without creating a change.
                    Ok(cx.spawn(async move |_, _| match receiver.recv().await {
                        Ok(result) => result,
                        Err(_) => Ok(ProjectTransaction::default()),
                    }))
                }
                IssueAction::Draft {
                    stamp,
                    index,
                    intent,
                } => {
                    let path =
                        buffer_path(buffer.read(cx), cx).context(ui::t("Document unavailable"))?;
                    service.draft(path, stamp, index, intent, window, cx);
                    Ok(Task::ready(Ok(ProjectTransaction::default())))
                }
            }
        });
        match result.and_then(|result| result) {
            Ok(task) => task,
            Err(error) => Task::ready(Err(error)),
        }
    }
}

fn origin(
    service: &QualityService,
    buffer: &Entity<Buffer>,
    path: &Path,
    issue: &Issue,
    fix: usize,
) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    let mut hasher = DefaultHasher::new();
    (
        service.workspace.entity_id(),
        buffer.entity_id(),
        path,
        issue,
        fix,
    )
        .hash(&mut hasher);
    hasher.finish()
}

struct FixPlan {
    request_id: u64,
    path: PathBuf,
    stamp: u64,
    index: usize,
    fix_index: usize,
    origin: u64,
    source: scope::Source,
    buffer: Entity<Buffer>,
    had_editor: bool,
    version: clock::Global,
    disk: DiskState,
    rule: String,
    fix: Fix,
    edits: Vec<(Range<usize>, String)>,
}

struct Target<'a> {
    report: &'a FileResult,
    issue: &'a Issue,
    fix: &'a Fix,
    location: ProjectPath,
    max_bytes: usize,
}

impl Target<'_> {
    fn document(
        &self,
        service: &QualityService,
        path: &Path,
        cx: &App,
    ) -> Result<(Entity<Buffer>, DiskState)> {
        let project = service.project.read(cx);
        let changed = ui::t("Document changed. Reanalyze before applying this fix");
        let buffer = project.get_open_buffer(&self.location, cx).context(ui::t(
            "Open and reanalyze the file before applying this fix",
        ))?;
        let document = buffer.read(cx);
        ensure!(
            !document.read_only(),
            ui::t("Analysis paused or file read-only")
        );
        ensure!(
            !document.has_conflict(),
            ui::t("Resolve all conflicts before applying.")
        );
        let entry = project
            .entry_for_path(&self.location, cx)
            .context(changed)?;
        let file = document.file().context(changed)?;
        let disk = file.disk_state();
        ensure!(
            disk.exists()
                && project::File::from_dyn(Some(file)).and_then(project::File::project_entry_id)
                    == Some(entry.id)
                && buffer_path(document, cx).as_deref() == Some(path)
                && document.len() <= self.max_bytes
                && self.report.matches(&buffer, cx),
            changed
        );
        offsets(document.as_text_snapshot(), self.issue.range)
            .context(ui::t("Invalid issue location"))?;
        Ok((buffer, disk))
    }
}

impl FixPlan {
    fn check(&self, service: &QualityService, cx: &App) -> Result<()> {
        ensure!(
            self.request_id == service.request_id,
            ui::t("Issue changed. Analyze the file again")
        );
        let current = service.fix_target(&self.path, self.stamp, self.index, self.fix_index, cx)?;
        let (buffer, disk) = current.document(service, &self.path, cx)?;
        ensure!(
            current.report.source.as_ref() == Some(&self.source)
                && buffer == self.buffer
                && disk == self.disk
                && (!self.had_editor
                    || service.tracked.values().any(|(path, _)| path == &self.path))
                && self.buffer.read(cx).as_text_snapshot().version() == &self.version
                && current.issue.rule == self.rule
                && current.fix == &self.fix
                && origin(
                    service,
                    &self.buffer,
                    &self.path,
                    current.issue,
                    self.fix_index
                ) == self.origin,
            ui::t("Document changed. Reanalyze before applying this fix")
        );
        Ok(())
    }
}

fn checked_edits(
    snapshot: &text::BufferSnapshot,
    fix: &Fix,
) -> Result<Vec<(Range<usize>, String)>> {
    let limit = ui::t("This fix is too large to preview safely");
    ensure!(fix.edits.len() <= 256, limit);
    let mut remaining = 64 * 1024usize;
    let mut edits = Vec::with_capacity(fix.edits.len());
    for edit in &fix.edits {
        let range = offsets(snapshot, edit.range).context(ui::t("Invalid fix position"))?;
        remaining = remaining
            .checked_sub(range.len())
            .and_then(|remaining| remaining.checked_sub(edit.text.len()))
            .context(limit)?;
        let mut text = edit.text.clone();
        text::LineEnding::normalize(&mut text);
        ensure!(
            !snapshot.chars_for_range(range.clone()).eq(text.chars()),
            ui::t("Fix did not change the document")
        );
        edits.push((range, text));
    }
    edits.sort_by_key(|(range, _)| range.start);
    ensure!(
        !edits.is_empty()
            && edits.windows(2).all(|pair| {
                let [left, right] = pair else { return false };
                left.0.start != right.0.start && left.0.end <= right.0.start
            }),
        ui::t("Empty or overlapping edits")
    );
    // A deletion followed by insertion at its end can cancel out even
    // though neither operation is a no-op in isolation.
    for group in edits
        .chunk_by(|left, right| left.0.end == right.0.start)
        .filter(|group| group.len() > 1)
    {
        let Some((first, last)) = group.first().zip(group.last()) else {
            continue;
        };
        ensure!(
            !snapshot
                .chars_for_range(first.0.start..last.0.end)
                .eq(group.iter().flat_map(|(_, text)| text.chars())),
            ui::t("Fix did not change the document")
        );
    }
    Ok(edits)
}

impl QualityService {
    fn fix_target(
        &self,
        path: &Path,
        stamp: u64,
        index: usize,
        fix: usize,
        cx: &App,
    ) -> Result<Target<'_>> {
        let unavailable = ui::t("Analysis paused or file read-only");
        let changed = ui::t("Document changed. Reanalyze before applying this fix");
        ensure!(self.blocked(cx).is_none(), unavailable);
        let report = self
            .results
            .get(path)
            .context(ui::t("Reanalyze the file before applying this fix"))?;
        ensure!(
            report.stamp == stamp && report.source_current(self, path, cx),
            changed
        );
        let issue = report
            .issues
            .get(index)
            .context(ui::t("Issue is no longer available"))?;
        let fix = issue
            .fixes
            .get(fix)
            .context(ui::t("Fix no longer available"))?;
        let (location, _, config) = self.config(path, cx).context(unavailable)?;
        let project = self.project.read(cx);
        ensure!(
            project::symbol_index::can_inspect_source(project, &location, true, cx),
            unavailable
        );
        ensure!(
            !issue.rule.is_empty()
                && !panel::disabled_rules(cx).any(|rule| rule == issue.rule)
                && config
                    .rules
                    .as_ref()
                    .and_then(|rules| rules.get(&issue.rule))
                    .is_none_or(|rule| rule.enabled != Some(false)),
            ui::t("Fix no longer available")
        );
        Ok(Target {
            report,
            issue,
            fix,
            location,
            max_bytes: file_limit(&config),
        })
    }

    fn prepare_fix(
        &self,
        path: PathBuf,
        stamp: u64,
        index: usize,
        fix_index: usize,
        cx: &App,
    ) -> Result<FixPlan> {
        let target = self.fix_target(&path, stamp, index, fix_index, cx)?;
        let (buffer, disk) = target.document(self, &path, cx)?;
        let snapshot = buffer.read(cx).as_text_snapshot();
        let edits = checked_edits(snapshot, target.fix)?;
        Ok(FixPlan {
            request_id: self.request_id,
            origin: origin(self, &buffer, &path, target.issue, fix_index),
            had_editor: self.tracked.values().any(|(open, _)| open == &path),
            path,
            stamp,
            index,
            fix_index,
            source: target
                .report
                .source
                .clone()
                .context(ui::t("Fix no longer available"))?,
            version: snapshot.version().clone(),
            buffer,
            disk,
            rule: target.issue.rule.clone(),
            fix: target.fix.clone(),
            edits,
        })
    }

    fn apply_checked(&self, plan: FixPlan, cx: &mut App) -> Result<ProjectTransaction> {
        plan.check(self, cx)?;
        let buffer = plan.buffer;
        let transaction = buffer
            .update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.edit_non_coalesce(plan.edits, None, cx)?;
                buffer.finalize_last_transaction().cloned()
            })
            .context(ui::t("Fix did not change the document"))?;
        // A panel invocation bypasses Editor::confirm_code_action. Each split
        // has its own selection and can independently receive the next undo.
        if let Some(workspace) = self.workspace.upgrade() {
            let editors = workspace
                .read(cx)
                .items_of_type::<Editor>(cx)
                .filter(|editor| {
                    editor.read(cx).buffer().read(cx).as_singleton().as_ref() == Some(&buffer)
                })
                .collect::<Vec<_>>();
            for editor in editors {
                editor.update(cx, |editor, _| {
                    editor.record_initial_transaction(transaction.id)
                });
            }
        }
        Ok(ProjectTransaction(
            [(buffer, transaction)].into_iter().collect(),
        ))
    }

    pub(super) fn preview_fix(
        &mut self,
        path: PathBuf,
        stamp: u64,
        index: usize,
        fix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A scan or Agent draft can retain a buffer after its final editor
        // closes. Do not leave the only copy of an unsaved edit in the modal.
        if !self.tracked.values().any(|(open, _)| open == &path) {
            cx.defer_in(window, move |service, window, cx| {
                if !Workspace::for_window(window, cx)
                    .is_some_and(|workspace| workspace.entity_id() == service.workspace.entity_id())
                {
                    return;
                }
                match service.fix_target(&path, stamp, index, fix, cx) {
                    Ok(target) => {
                        let range = target.issue.range;
                        service.status =
                            ui::t("Open and reanalyze the file before applying this fix").into();
                        service.reveal(path, range, window, cx);
                    }
                    Err(error) => service.status = error.to_string(),
                }
                cx.notify();
            });
            return;
        }
        match self.prepare_fix(path, stamp, index, fix, cx) {
            Ok(plan) => preview::show(plan, None, window, cx),
            Err(error) => {
                self.status = error.to_string();
                cx.notify();
            }
        }
    }

    pub(super) fn reveal(
        &mut self,
        path: PathBuf,
        range: [u32; 4],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reveal_with_actions(path, range, false, window, cx)
    }

    pub(super) fn reveal_with_actions(
        &mut self,
        path: PathBuf,
        range: [u32; 4],
        actions: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(location) = self
            .project
            .read(cx)
            .project_path_for_absolute_path(&path, cx)
        else {
            return;
        };
        let workspace = self.workspace.clone();
        // A Sonar-only file may never receive a compiler notification. Bind the
        // menu to the selected report, even if JDT has not published anything.
        let report = self.java.files.get(&path).cloned();
        cx.spawn_in(window, async move |service, cx| {
            let item = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(location, None, true, window, cx)
                })?
                .await?;
            if let Some(editor) = item.downcast::<Editor>() {
                if actions
                    && !service.read_with(cx, |service, cx| {
                        service.blocked(cx).is_none()
                            && service.config(&path, cx).is_some()
                            && report
                                .as_ref()
                                .zip(service.java.files.get(&path))
                                .is_some_and(|(selected, current)| Arc::ptr_eq(selected, current))
                    })?
                {
                    return Ok(());
                }
                editor.update_in(cx, |editor, window, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton()
                        && let Some(range) = offsets(buffer.read(cx).as_text_snapshot(), range)
                    {
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::fit()),
                            window,
                            cx,
                            |selections| {
                                selections
                                    .select_ranges([MultiBufferOffset(range.start)
                                        ..MultiBufferOffset(range.end)])
                            },
                        );
                        if actions {
                            editor.toggle_code_actions(
                                &editor::actions::ToggleCodeActions::default(),
                                window,
                                cx,
                            );
                        }
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}
