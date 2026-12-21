use super::agent::Intent;
use super::*;
use anyhow::ensure;
use editor::{CodeActionProvider, MultiBufferOffset, SelectionEffects, scroll::Autoscroll};
use gpui::TaskExt as _;
use project::{CodeAction, LspAction, ProjectTransaction};
use std::{ops::Range, sync::Arc};
use text::{Bias, PointUtf16, Unclipped};

#[derive(serde::Serialize, Deserialize)]
enum IssueAction {
    Fix {
        stamp: u64,
        index: usize,
        fix: usize,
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
                for (fix_index, fix) in issue.fixes.iter().enumerate() {
                    let action = lsp::CodeAction {
                        title: format!("Sonar · {} · {}", issue.rule, fix.message),
                        kind: Some(lsp::CodeActionKind::QUICKFIX),
                        data: Some(serde_json::json!(IssueAction::Fix {
                            stamp: result.stamp,
                            index,
                            fix: fix_index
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
            let LspAction::Action(action) = action.lsp_action else {
                anyhow::bail!("Unexpected Code Quality action")
            };
            match serde_json::from_value(action.data.context("Missing issue identifier")?)? {
                IssueAction::Fix { stamp, index, fix } => {
                    service.apply_checked(buffer, stamp, index, fix, cx)
                }
                IssueAction::Draft {
                    stamp,
                    index,
                    intent,
                } => {
                    let path =
                        buffer_path(buffer.read(cx), cx).context(ui::t("Document unavailable"))?;
                    service.draft(path, stamp, index, intent, window, cx);
                    Ok(ProjectTransaction::default())
                }
            }
        });
        Task::ready(result.and_then(|result| result))
    }
}

impl QualityService {
    fn apply_checked(
        &self,
        buffer: Entity<Buffer>,
        stamp: u64,
        index: usize,
        fix: usize,
        cx: &mut App,
    ) -> Result<ProjectTransaction> {
        ensure!(
            self.blocked(cx).is_none() && !buffer.read(cx).read_only(),
            ui::t("Analysis paused or file read-only")
        );
        let path = buffer_path(buffer.read(cx), cx).context(ui::t("Document unavailable"))?;
        let result = self
            .results
            .get(&path)
            .context(ui::t("Reanalyze the file before applying this fix"))?;
        ensure!(
            result.stamp == stamp && result.matches(&buffer, cx),
            ui::t("Document changed. Reanalyze before applying this fix")
        );
        let fix = result
            .issues
            .get(index)
            .and_then(|issue| issue.fixes.get(fix))
            .context(ui::t("Fix no longer available"))?;
        let snapshot = buffer.read(cx).as_text_snapshot();
        let mut edits = fix
            .edits
            .iter()
            .map(|edit| {
                Ok((
                    offsets(snapshot, edit.range).context(ui::t("Invalid fix position"))?,
                    edit.text.clone(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        edits.sort_by_key(|(range, _)| range.start);
        ensure!(
            !edits.is_empty()
                && edits
                    .windows(2)
                    .all(|pair| pair[0].0.end <= pair[1].0.start),
            ui::t("Empty or overlapping edits")
        );
        let transaction = buffer
            .update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.edit_non_coalesce(edits, None, cx)?;
                buffer.finalize_last_transaction().cloned()
            })
            .context(ui::t("Fix did not change the document"))?;
        Ok(ProjectTransaction(
            [(buffer, transaction)].into_iter().collect(),
        ))
    }

    pub(super) fn apply_fix(
        &mut self,
        path: PathBuf,
        index: usize,
        fix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(result) = self.results.get(&path) else {
            return;
        };
        let Some(location) = self
            .project
            .read(cx)
            .project_path_for_absolute_path(&path, cx)
        else {
            return;
        };
        let Some(buffer) = self.project.read(cx).get_open_buffer(&location, cx) else {
            self.status = ui::t("Open and reanalyze the file before applying this fix").into();
            if let Some(issue) = result.issues.get(index) {
                self.reveal(path, issue.range, window, cx);
            }
            cx.notify();
            return;
        };
        if let Err(error) = self.apply_checked(buffer, result.stamp, index, fix, cx) {
            self.status = error.to_string();
            cx.notify();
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
