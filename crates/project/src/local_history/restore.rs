use super::{HistoryOperation, HistorySource};
use crate::{Project, ProjectTransaction};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, Diff};
use std::collections::BTreeSet;

impl Project {
    pub fn restore_local_history(
        &mut self,
        operation: HistoryOperation,
        selected: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> Task<Result<ProjectTransaction>> {
        let indices = selected.iter().copied().collect::<BTreeSet<_>>();
        if indices.is_empty()
            || indices.len() != selected.len()
            || indices.iter().any(|index| {
                *index >= operation.changes.len() || operation.conflicts.contains(index)
            })
            || (operation.entry.saved && indices.len() != operation.changes.len())
        {
            return Task::ready(Err(anyhow::anyhow!(
                "Invalid or conflicting local history selection"
            )));
        }
        if operation.entry.source.is_file_operation() {
            let saved = self.restore_file_history(operation, cx);
            return cx.spawn(async move |_, _| {
                saved.await?;
                Ok(ProjectTransaction::default())
            });
        }
        let check = self.check_local_history(&operation, selected.clone(), cx);
        cx.spawn(async move |project, cx| {
            check.await?;
            if operation.entry.source == HistorySource::Java {
                project
                    .update(cx, |project, cx| {
                        project.restore_saved_refactoring(operation, cx)
                    })?
                    .await?;
                return Ok(ProjectTransaction::default());
            }
            let mut prepared = Vec::with_capacity(indices.len());
            for index in indices {
                let change = operation
                    .changes
                    .get(index)
                    .context("History file no longer exists")?;
                let path = change
                    .old_path
                    .as_deref()
                    .context("Missing local history source")?;
                ensure!(
                    change.new_path.as_deref() == Some(path),
                    "Cannot move a buffer during restore"
                );
                let request = project.update(cx, |project, cx| {
                    ensure!(
                        project.local_history_current(&operation, cx),
                        "Local history changed"
                    );
                    let location = project
                        .find_project_path(path, cx)
                        .context("Local history worktree unavailable")?;
                    ensure!(
                        location.worktree_id == operation.tree,
                        "Local history worktree changed"
                    );
                    anyhow::Ok(project.open_buffer(location, cx))
                })??;
                let buffer = request.await?;
                let (text, diff) = buffer.read_with(cx, |buffer, cx| {
                    (
                        buffer.as_text_snapshot().as_rope().clone(),
                        buffer.diff(change.before.clone(), cx),
                    )
                });
                let expected = change.after.clone();
                ensure!(
                    cx.background_spawn(async move { text.to_string() == expected })
                        .await,
                    "File changed since history preview"
                );
                prepared.push((buffer, diff.await));
            }
            project
                .update(cx, |project, cx| {
                    project.check_local_history(&operation, selected, cx)
                })?
                .await?;
            project.update(cx, |project, cx| {
                ensure!(
                    project.local_history_current(&operation, cx) && !project.is_read_only(cx),
                    "Local history changed"
                );
                apply_buffers(prepared, cx)
            })?
        })
    }
}

fn apply_buffers(changes: Vec<(Entity<Buffer>, Diff)>, cx: &mut App) -> Result<ProjectTransaction> {
    let mut unique = collections::HashSet::default();
    for (handle, diff) in &changes {
        let buffer = handle.read(cx);
        ensure!(
            unique.insert(handle.entity_id())
                && !buffer.read_only()
                && !buffer.has_conflict()
                && buffer.version() == diff.base_version
                && !diff.edits.is_empty(),
            "Local history target changed. Reopen the preview"
        );
    }

    // Reserve every editor transaction before touching any text. An active outer
    // transaction would steal the undo boundary for the rest of this group.
    let mut reserved = Vec::with_capacity(changes.len());
    for (buffer, diff) in changes {
        let transaction = buffer.update(cx, |buffer, _| {
            buffer.finalize_last_transaction();
            buffer.start_transaction()
        });
        reserved.push((buffer, diff));
        if transaction.is_none() {
            for (handle, _) in reserved {
                handle.update(cx, |buffer, cx| buffer.end_transaction(cx));
            }
            anyhow::bail!("Another edit is active. Retry the restore");
        }
    }
    let mut restored = ProjectTransaction::default();
    for (buffer, diff) in reserved {
        let transaction = buffer.update(cx, |buffer, cx| {
            // The file keeps its own line ending. Stored buffer text is normalized.
            buffer.edit(diff.edits, None, cx);
            buffer.end_transaction(cx);
            buffer.finalize_last_transaction().cloned()
        });
        if let Some(transaction) = transaction {
            restored.0.insert(buffer, transaction);
        }
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn local_history_reserves_the_entire_group_before_restoring(cx: &mut TestAppContext) {
        let first = cx.new(|cx| Buffer::local("after one", cx));
        let second = cx.new(|cx| Buffer::local("after two", cx));
        let original = first.read_with(cx, |buffer, _| buffer.version());
        let prepare = |cx: &mut TestAppContext| {
            [first.clone(), second.clone()].map(|buffer| {
                let request = buffer.read_with(cx, |buffer, cx| buffer.diff("before", cx));
                (buffer, request)
            })
        };
        let mut changes = Vec::new();
        for (buffer, diff) in prepare(cx) {
            changes.push((buffer, diff.await));
        }
        second.update(cx, |buffer, _| buffer.start_transaction());
        assert!(cx.update(|cx| apply_buffers(changes, cx)).is_err());
        assert_eq!(first.read_with(cx, |buffer, _| buffer.version()), original);
        second.update(cx, |buffer, cx| buffer.end_transaction(cx));
        let mut changes = Vec::new();
        for (buffer, diff) in prepare(cx) {
            changes.push((buffer, diff.await));
        }
        let transaction = cx.update(|cx| apply_buffers(changes, cx)).expect("restore");
        assert_eq!(transaction.0.len(), 2);
        for (handle, transaction) in transaction.0 {
            handle.update(cx, |buffer, cx| {
                assert_eq!(buffer.text(), "before");
                assert!(buffer.undo_transaction(transaction.id, cx));
            });
        }
        assert_eq!(first.read_with(cx, |buffer, _| buffer.text()), "after one");
        assert_eq!(second.read_with(cx, |buffer, _| buffer.text()), "after two");
    }
}
