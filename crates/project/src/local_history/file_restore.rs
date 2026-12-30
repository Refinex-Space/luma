use super::{BLOCKED, CONFLICT, HistoryChange, HistoryOperation, HistorySource, STALE, storage};
use crate::{Event, Project, ProjectPath, Worktree, refactoring::disk};
use anyhow::{Context as _, Result, ensure};
use collections::HashSet;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task};
use language::{Buffer, Capability, Diff, DiskState, File as _};
use postage::prelude::Stream as _;
use std::{
    collections::BTreeMap,
    fs::Permissions,
    path::{Path, PathBuf},
    sync::Arc,
};
use worktree::File;

struct OpenTarget {
    path: ProjectPath,
    buffer: Entity<Buffer>,
    version: clock::Global,
}

struct Restore {
    operation: HistoryOperation,
    tree: Entity<Worktree>,
    changes: Vec<HistoryChange>,
    paths: HashSet<ProjectPath>,
    documents: BTreeMap<usize, OpenTarget>,
    before: Vec<Option<disk::Identity>>,
}

impl Project {
    pub fn restore_file_history(
        &mut self,
        operation: HistoryOperation,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        if !operation.entry.source.is_file_operation()
            || !operation
                .changes
                .iter()
                .any(|change| change.old_path != change.new_path || change.before != change.after)
        {
            return Task::ready(Err(anyhow::anyhow!(BLOCKED)));
        }
        let selected = (0..operation.changes.len()).collect();
        let check = self.check_local_history(&operation, selected, cx);
        cx.spawn(async move |project, cx| {
            check.await?;
            let project = project.upgrade().context(STALE)?;
            let restore = Restore::prepare(operation, &project, cx).await?;
            // Identity and permissions must still describe the approved revision
            // after collecting live file metadata and computing the inverse.
            project
                .update(cx, |project, cx| {
                    project.check_local_history(
                        &restore.operation,
                        (0..restore.changes.len()).collect(),
                        cx,
                    )
                })
                .await?;
            project.update(cx, |project, cx| restore.reserve(project, cx))?;

            // The UI may be destroyed while the first file is being replaced.
            // From reservation onwards, the transaction owns its own rollback.
            let (done, reply) = futures::channel::oneshot::channel();
            cx.spawn(async move |cx| {
                let outcome = restore.commit(&project, cx).await;
                if let Err(Err(_error)) = done.send(outcome) {
                    log::warn!("Local history restore failed after its window closed");
                }
            })
            .detach();
            reply.await.context(STALE)?
        })
    }
}

impl Restore {
    async fn prepare(
        operation: HistoryOperation,
        project: &Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let scope = &operation.session.scope;
        let tree = operation.session.handle.upgrade().context(STALE)?;
        let mut changes = Vec::with_capacity(operation.changes.len());
        let mut before = Vec::with_capacity(operation.changes.len());
        ensure!(
            operation.record.files.len() == operation.changes.len(),
            STALE
        );
        for (item, change) in operation.record.files.iter().zip(&operation.changes) {
            let identity =
                if let Some(path) = &change.new_path {
                    let (text, identity) = disk::read(scope.filesystem.as_ref(), &scope.root, path)
                        .await?
                        .context(CONFLICT)?;
                    ensure!(
                        text == change.after
                            && item.after_disk().is_some_and(|observed| observed
                                .matches_metadata(identity.inode, identity.mtime)),
                        CONFLICT
                    );
                    Some(identity)
                } else {
                    ensure!(item.after_disk().is_none(), STALE);
                    None
                };
            before.push(identity);
            changes.push(HistoryChange {
                old_path: change.new_path.clone(),
                new_path: change.old_path.clone(),
                before: change.after.clone(),
                after: change.before.clone(),
            });
        }
        operation
            .checkout
            .verify_checkout(scope.filesystem.as_ref())
            .await?;
        let mut paths = HashSet::default();
        let mut documents = BTreeMap::new();
        project.update(cx, |project, cx| {
            ensure!(project.local_history_current(&operation, cx), STALE);
            let mut seen = HashSet::default();
            for (index, change) in changes.iter().enumerate() {
                for path in change.old_path.iter().chain(
                    change
                        .new_path
                        .iter()
                        .filter(|new| Some(*new) != change.old_path.as_ref()),
                ) {
                    let location = operation.session.path(project, path, cx)?;
                    ensure!(paths.insert(location.clone()), CONFLICT);
                    project.check_entry_write(&location, None, cx)?;
                    if let Some(buffer) = project.get_open_buffer(&location, cx) {
                        let live = buffer.read(cx);
                        ensure!(
                            !documents.contains_key(&index)
                                && seen.insert(buffer.entity_id())
                                && !live.is_dirty()
                                && !live.has_unsaved_edits()
                                && !live.read_only()
                                && !live.has_conflict()
                                && live.encoding() == encoding_rs::UTF_8
                                && !live.has_bom(),
                            CONFLICT
                        );
                        // Never redirect an unrelated deleted editor to the
                        // source of a move. A restored deletion may reconnect.
                        if change.old_path.as_ref() != Some(path) {
                            ensure!(
                                change.old_path.is_none()
                                    && live
                                        .file()
                                        .is_some_and(|file| file.disk_state().is_deleted()),
                                CONFLICT
                            );
                        }
                        documents.insert(
                            index,
                            OpenTarget {
                                path: location,
                                version: live.version(),
                                buffer,
                            },
                        );
                    }
                }
            }
            anyhow::Ok(())
        })?;
        Ok(Self {
            operation,
            tree,
            changes,
            paths,
            documents,
            before,
        })
    }

    fn reserve(&self, project: &mut Project, cx: &mut Context<Project>) -> Result<()> {
        ensure!(project.local_history_current(&self.operation, cx), STALE);
        for path in &self.paths {
            project.check_entry_write(path, None, cx)?;
        }
        for document in self.documents.values() {
            let buffer = document.buffer.read(cx);
            ensure!(
                project.get_open_buffer(&document.path, cx).as_ref() == Some(&document.buffer)
                    && !buffer.is_dirty()
                    && !buffer.has_unsaved_edits()
                    && !buffer.has_conflict()
                    && !buffer.read_only()
                    && buffer.version() == document.version,
                CONFLICT
            );
        }
        project
            .buffer_store()
            .update(cx, |store, _| store.reserve_edit_paths(self.paths.clone()))?;
        for document in self.documents.values() {
            document.buffer.update(cx, |buffer, cx| {
                buffer.set_capability(Capability::ReadOnly, cx)
            });
        }
        Ok(())
    }

    fn current(&self, project: &Project, cx: &mut App) -> Result<()> {
        let session = &self.operation.session;
        session.check(project, cx)?;
        ensure!(
            self.operation.checkout.is_current(project, cx)
                && session.record_allowed(project, &self.operation.record, cx),
            STALE
        );
        for document in self.documents.values() {
            let live = document.buffer.read(cx);
            ensure!(
                project.get_open_buffer(&document.path, cx).as_ref() == Some(&document.buffer)
                    && live.version() == document.version
                    && !live.has_unsaved_edits()
                    && live.capability() == Capability::ReadOnly
                    && live.encoding() == encoding_rs::UTF_8
                    && !live.has_bom()
                    && !live.has_conflict(),
                CONFLICT
            );
        }
        Ok(())
    }

    async fn refresh(&self, cx: &mut AsyncApp) -> Result<()> {
        let mut refresh = self.tree.update(cx, |tree, _| {
            let paths = self.paths.iter().map(|path| path.path.clone()).collect();
            Ok::<_, anyhow::Error>(
                tree.as_local()
                    .context(STALE)?
                    .refresh_entries_for_paths(paths),
            )
        })?;
        refresh.recv().await;
        Ok(())
    }

    async fn verify(&self, after: &[Option<disk::Identity>]) -> Result<()> {
        let scope = &self.operation.session.scope;
        for (change, identity) in self.changes.iter().zip(after) {
            if let Some(path) = &change.new_path {
                disk::check(
                    scope.filesystem.as_ref(),
                    &scope.root,
                    path,
                    Some((&change.after, identity.as_ref().context(STALE)?)),
                )
                .await?;
            }
            if change.old_path != change.new_path
                && let Some(path) = &change.old_path
            {
                disk::check(scope.filesystem.as_ref(), &scope.root, path, None).await?;
            }
        }
        self.operation
            .checkout
            .verify_checkout(scope.filesystem.as_ref())
            .await
    }

    fn update_buffers(
        &self,
        project: &mut Project,
        after: &[Option<disk::Identity>],
        mut diffs: BTreeMap<usize, Diff>,
        cx: &mut Context<Project>,
    ) -> Result<()> {
        self.current(project, cx)?;
        let session = &self.operation.session;
        let mut updates = Vec::new();
        for (index, (change, identity)) in self.changes.iter().zip(after).enumerate() {
            let entry = if let Some(path) = &change.new_path {
                let location = session.path(project, path, cx)?;
                let entry = project.entry_for_path(&location, cx).context(STALE)?;
                ensure!(
                    identity.as_ref().is_some_and(|identity| entry.is_file()
                        && entry.inode == identity.inode
                        && entry.mtime == Some(identity.mtime)),
                    STALE
                );
                Some(File::for_entry(entry.clone(), self.tree.clone()))
            } else {
                None
            };
            let Some(document) = self.documents.get(&index) else {
                continue;
            };
            let file = if let Some(file) = entry {
                file
            } else {
                let mut file = File::from_dyn(document.buffer.read(cx).file())
                    .context(STALE)?
                    .clone();
                file.disk_state = DiskState::Deleted;
                file.entry_id = None;
                Arc::new(file)
            };
            let diff = diffs.remove(&index);
            ensure!(
                diff.as_ref()
                    .is_none_or(|diff| diff.base_version == document.version),
                CONFLICT
            );
            updates.push((document.buffer.clone(), file, diff));
        }
        // Apply all editor updates synchronously after every target is known
        // to be valid. Grouped resource changes have one persisted inverse.
        for (buffer, file, diff) in updates {
            buffer.update(cx, |buffer, cx| {
                buffer.set_capability(Capability::ReadWrite, cx);
                if let Some(diff) = diff {
                    buffer.finalize_last_transaction();
                    if let Some(id) = buffer.apply_diff(diff, cx) {
                        buffer.finalize_last_transaction();
                        if self.changes.len() != 1
                            || self
                                .changes
                                .first()
                                .is_some_and(|change| change.old_path != change.new_path)
                        {
                            buffer.forget_transaction(id);
                        }
                    }
                }
            });
            let version = file.disk_state().mtime().map(|_| buffer.read(cx).version());
            project.buffer_store().update(cx, |store, cx| {
                store.finish_edit_file(buffer, file, version, cx)
            });
        }
        cx.emit(Event::LocalHistoryChanged(session.tree));
        Ok(())
    }

    async fn publish(
        &self,
        project: &Entity<Project>,
        journal: &mut disk::Journal,
        directories: &mut Parents,
        inverse: &mut Option<String>,
        cx: &mut AsyncApp,
    ) -> Result<String> {
        let scope = &self.operation.session.scope;
        let mut after = Vec::with_capacity(self.changes.len());
        for (index, change) in self.changes.iter().enumerate() {
            if let Some(path) = &change.new_path {
                directories
                    .ensure(&scope.root, path, scope.filesystem.as_ref())
                    .await?;
            }
            project.update(cx, |project, cx| self.current(project, cx))?;
            let item = self.operation.record.files.get(index).context(STALE)?;
            let original = self.before.get(index).context(STALE)?.as_ref();
            let permissions = permissions(item.before_disk(), original);
            after.push(journal.write(index, change, original, permissions).await?);
        }
        self.refresh(cx).await?;
        let mut diffs = BTreeMap::new();
        for (&index, document) in &self.documents {
            let change = self.changes.get(index).context(STALE)?;
            if change.new_path.is_some() {
                let diff = document
                    .buffer
                    .read_with(cx, |buffer, cx| buffer.diff(change.after.clone(), cx))
                    .await;
                diffs.insert(index, diff);
            }
        }
        self.verify(&after).await?;
        project.update(cx, |project, cx| self.current(project, cx))?;
        let record_scope = scope.clone();
        let changes = self.changes.clone();
        let before = self
            .operation
            .record
            .files
            .iter()
            .map(|item| item.after_disk().cloned())
            .collect();
        let id = cx
            .background_spawn(async move {
                let prepared =
                    record_scope.prepare_disk(HistorySource::Restore, changes, before)?;
                record_scope.publish(prepared)
            })
            .await?;
        *inverse = Some(id.clone());
        self.verify(&after).await?;
        project.update(cx, |project, cx| {
            self.update_buffers(project, &after, diffs, cx)
        })?;
        Ok(id)
    }

    async fn commit(self, project: &Entity<Project>, cx: &mut AsyncApp) -> Result<String> {
        let scope = &self.operation.session.scope;
        let mut journal = disk::Journal::new(scope.filesystem.clone(), scope.root.clone());
        let mut directories = Parents::default();
        let mut inverse = None;
        let result = match self
            .publish(project, &mut journal, &mut directories, &mut inverse, cx)
            .await
        {
            Ok(id) => {
                if journal.finish(&self.changes, &self.before).await.is_err() {
                    log::warn!("A restored file's backup could not be removed");
                    project.update(cx, |_, cx| {
                        cx.emit(Event::Toast {
                            notification_id: "local-history-cleanup".into(),
                            message: i18n::t(
                                "Files restored. A local backup could not be removed.",
                            )
                            .to_owned(),
                            link: None,
                        })
                    });
                }
                Ok(id)
            }
            Err(error) => {
                let mut failed = false;
                if let Some(id) = inverse {
                    let cleanup = scope.clone();
                    failed |= cx
                        .background_spawn(async move { cleanup.remove(Some(vec![id])) })
                        .await
                        .is_err();
                }
                failed |= journal.rollback(&self.changes, &self.before).await.is_err();
                failed |= directories
                    .rollback(scope.filesystem.as_ref())
                    .await
                    .is_err();
                failed |= self.refresh(cx).await.is_err();
                if failed {
                    log::error!("Local history rollback needs manual review");
                    project.update(cx,|_,cx|cx.emit(Event::Toast{
                        notification_id:"local-history-recovery".into(),
                        message:i18n::t("Recovery was incomplete. Check the affected files and local backups.").to_owned(),
                        link:None,
                    }));
                }
                Err(error)
            }
        };
        project.update(cx, |project, cx| {
            project
                .buffer_store()
                .update(cx, |store, cx| store.release_edit_paths(cx));
            for document in self.documents.values() {
                document.buffer.update(cx, |buffer, cx| {
                    if buffer.capability() == Capability::ReadOnly {
                        buffer.set_capability(Capability::ReadWrite, cx);
                    }
                });
            }
            cx.notify();
        });
        result
    }
}

fn permissions(
    previous: Option<&storage::Fingerprint>,
    original: Option<&disk::Identity>,
) -> Option<Permissions> {
    #[cfg(unix)]
    if let Some(mode) = previous.and_then(storage::Fingerprint::mode) {
        use std::os::unix::fs::PermissionsExt as _;
        return Some(Permissions::from_mode(mode & 0o777));
    }
    #[cfg(not(unix))]
    let _mode = previous.and_then(storage::Fingerprint::mode);
    original.and_then(|source| source.permissions.clone())
}

#[derive(Default)]
struct Parents(Vec<(PathBuf, u64)>);

impl Parents {
    async fn ensure(&mut self, root: &Path, file: &Path, fs: &dyn fs::Fs) -> Result<()> {
        let parent = file.parent().context(BLOCKED)?;
        let mut directory = root.to_path_buf();
        for part in parent.strip_prefix(root)?.components() {
            ensure!(matches!(part, std::path::Component::Normal(_)), BLOCKED);
            let outer = directory.clone();
            directory.push(part);
            if let Some(meta) = fs.metadata(&directory).await? {
                ensure!(meta.is_dir && !meta.is_symlink, BLOCKED);
                continue;
            }
            ensure!(fs.canonicalize(&outer).await? == outer, STALE);
            let path = directory.clone();
            smol::unblock(move || {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt as _;
                    std::fs::DirBuilder::new().mode(0o700).create(path)
                }
                #[cfg(not(unix))]
                std::fs::create_dir(path)
            })
            .await?;
            let meta = fs.metadata(&directory).await?.context(STALE)?;
            ensure!(meta.is_dir && !meta.is_symlink, STALE);
            self.0.push((directory.clone(), meta.inode));
        }
        Ok(())
    }

    async fn rollback(&self, fs: &dyn fs::Fs) -> Result<()> {
        let mut clean = true;
        for (path, inode) in self.0.iter().rev() {
            let removed = async {
                let meta = fs.metadata(path).await?.context(STALE)?;
                ensure!(
                    meta.is_dir && !meta.is_symlink && meta.inode == *inode,
                    STALE
                );
                fs.remove_dir(path, Default::default()).await
            }
            .await;
            clean &= removed.is_ok();
        }
        ensure!(clean, STALE);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_history::tests::{open, setup};
    use gpui::TestAppContext;
    use std::fs;

    #[gpui::test]
    async fn local_history_collision_during_restore_keeps_the_new_file_and_rolls_back_the_group(
        cx: &mut TestAppContext,
    ) {
        let (_temporary, root) = setup(cx);
        let folder = root.join("src/orders");
        fs::create_dir(&folder).expect("directory");
        fs::write(folder.join("first.txt"), "first").expect("first");
        fs::write(folder.join("second.txt"), "second").expect("second");
        let (project, tree) = open(&root, cx).await;
        let id = project.read_with(cx, |project, cx| {
            let path = project.find_project_path(&folder, cx).expect("path");
            project.entry_for_path(&path, cx).expect("directory").id
        });
        project
            .update(cx, |project, cx| project.delete_entry(id, cx))
            .expect("remove")
            .await
            .expect("deleted");
        let history = project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("history");
        let preview = project
            .update(cx, |project, cx| {
                project.read_local_history(tree, history.first().expect("deletion").id.clone(), cx)
            })
            .await
            .expect("preview");
        assert_eq!(preview.changes.len(), 2);
        project
            .update(cx, |project, cx| {
                project.check_local_history(&preview, vec![0, 1], cx)
            })
            .await
            .expect("preflight");
        let restore = Restore::prepare(preview, &project, &mut cx.to_async())
            .await
            .expect("prepared");
        let [first, second] = restore.changes.as_slice() else {
            panic!("two targets");
        };
        let first = first.new_path.clone().expect("first file");
        let second = second.new_path.clone().expect("second file");
        project
            .update(cx, |project, cx| restore.reserve(project, cx))
            .expect("reserved");
        fs::create_dir(&folder).expect("another process recreates directory");
        fs::write(&second, "other writer").expect("competing save");
        assert!(restore.commit(&project, &mut cx.to_async()).await.is_err());
        assert!(!first.exists());
        assert_eq!(
            fs::read_to_string(&second).expect("new occupant"),
            "other writer"
        );
        assert_eq!(fs::read_dir(&folder).expect("directory").count(), 1);
        let history = project
            .update(cx, |project, cx| project.local_history(tree, cx))
            .await
            .expect("history after rollback");
        assert_eq!(history.len(), 1, "no inverse for a failed operation");
        let document = project
            .update(cx, |project, cx| project.open_local_buffer(&second, cx))
            .await
            .expect("released");
        document.read_with(cx, |document, _| {
            assert!(!document.read_only());
            assert_eq!(document.text(), "other writer");
        });
    }
}
