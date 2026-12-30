use super::*;
use fs::Fs;
use language::{Capability, File as _};
use postage::prelude::Stream as _;

pub(super) struct History {
    root: Root,
    generation: u64,
    title: String,
    changes: Vec<Change>,
    after: Vec<Option<disk::Identity>>,
    permissions: Vec<Option<std::fs::Permissions>>,
}

impl History {
    pub(super) async fn inverse(&self, cx: &mut AsyncApp) -> Result<JavaPreview> {
        let changes = self
            .changes
            .iter()
            .map(|change| Change {
                old_path: change.new_path.clone(),
                new_path: change.old_path.clone(),
                before: change.after.clone(),
                after: change.before.clone(),
                edit_count: change.edit_count,
                annotations: Vec::new(),
            })
            .collect();
        let mut preview = JavaPreview::new(
            self.root.clone(),
            self.title.clone(),
            changes,
            self.after.clone(),
            self.generation,
            true,
            cx,
        )
        .await?;
        preview.restore_permissions = self.permissions.clone();
        let fs = self.root.project.update(cx, |project, cx| {
            for path in preview
                .changes
                .iter()
                .flat_map(|change| change.old_path.iter())
            {
                let relative = self.root.relative(project, path, cx)?;
                if let Some(buffer) = project.get_open_buffer(
                    &ProjectPath {
                        worktree_id: self.root.id,
                        path: relative,
                    },
                    cx,
                ) {
                    preview.documents.insert(
                        path.clone(),
                        Document::capture(project, buffer, self.root.server_id, cx),
                    );
                }
            }
            preview.validate(project, cx)?;
            anyhow::Ok(project.fs().clone())
        })??;
        preview.check_disk(fs.as_ref()).await?;
        Ok(preview)
    }
}

impl JavaPreview {
    async fn check_disk(&self, fs: &dyn Fs) -> Result<()> {
        for (change, original) in self.changes.iter().zip(&self.before) {
            if let Some(path) = change.old_path.as_deref() {
                disk::check(
                    fs,
                    &self.root.path,
                    path,
                    Some((
                        &change.before,
                        original.as_ref().context("Missing original Java file")?,
                    )),
                )
                .await?;
            }
            if change.new_path != change.old_path
                && let Some(target) = change.new_path.as_deref()
            {
                disk::check(fs, &self.root.path, target, None).await?;
            }
        }
        Ok(())
    }

    fn paths(&self, project: &Project, cx: &App) -> Result<collections::HashSet<ProjectPath>> {
        self.changes
            .iter()
            .flat_map(|change| change.old_path.iter().chain(&change.new_path))
            .map(|path| {
                Ok(ProjectPath {
                    worktree_id: self.root.id,
                    path: self.root.relative(project, path, cx)?,
                })
            })
            .collect()
    }

    pub(super) fn reserve(&self, project: &mut Project, cx: &mut Context<Project>) -> Result<()> {
        ensure!(
            !project.java_refactoring.is_busy() && self.root.project == cx.weak_entity(),
            "Java refactoring unavailable"
        );
        self.validate(project, cx)?;
        let paths = self.paths(project, cx)?;
        let publication = Publication {
            tree: self.root.id,
            paths: paths.iter().map(|item| item.path.clone()).collect(),
            source_changed: false,
        };
        project
            .buffer_store()
            .update(cx, |store, _| store.reserve_edit_paths(paths))?;
        project.java_refactoring.publication = Some(publication);
        for document in self.documents.values() {
            document.buffer.update(cx, |buffer, cx| {
                buffer.set_capability(Capability::ReadOnly, cx)
            });
        }
        Ok(())
    }

    fn recheck(&self, project: &Project, cx: &mut App) -> Result<()> {
        self.root.check(project, cx)?;
        ensure!(
            project
                .java_refactoring
                .publication
                .as_ref()
                .is_some_and(|active| active.tree == self.root.id && !active.source_changed),
            "Java project changed. Request another preview"
        );
        self.paths(project, cx)?;
        for (path, document) in &self.documents {
            let buffer = document.buffer.read(cx);
            let location = ProjectPath {
                worktree_id: self.root.id,
                path: self.root.relative(project, path, cx)?,
            };
            ensure!(
                project.get_open_buffer(&location, cx).as_ref() == Some(&document.buffer)
                    && buffer
                        .file()
                        .and_then(|file| file.as_local())
                        .is_some_and(|file| file.abs_path(cx) == *path),
                "An open document was moved during refactoring"
            );
            ensure!(
                document.unchanged(buffer)
                    && buffer.capability() == Capability::ReadOnly
                    && !buffer.has_conflict()
                    && !buffer.is_dirty(),
                "An open document changed during refactoring"
            );
        }
        Ok(())
    }

    async fn refresh(&self, cx: &mut AsyncApp) -> Result<()> {
        let mut refresh = self.root.tree.update(cx, |tree, _| {
            let paths = self
                .changes
                .iter()
                .flat_map(|change| change.old_path.iter().chain(&change.new_path))
                .map(|path| {
                    Ok(Arc::<RelPath>::from(RelPath::new(
                        path.strip_prefix(&self.root.path)?,
                        path::PathStyle::local(),
                    )?))
                })
                .collect::<Result<Vec<_>>>()?;
            anyhow::Ok(
                tree.as_local()
                    .context("Java worktree is no longer local")?
                    .refresh_entries_for_paths(paths),
            )
        })?;
        refresh.recv().await;
        Ok(())
    }

    async fn publish(
        &self,
        project: &Entity<Project>,
        journal: &mut disk::Journal,
        fs: &dyn Fs,
        cx: &mut AsyncApp,
    ) -> Result<Vec<Option<disk::Identity>>> {
        let mut after = Vec::new();
        for (index, (change, original)) in self.changes.iter().zip(&self.before).enumerate() {
            project.update(cx, |project, cx| self.recheck(project, cx))?;
            #[cfg(test)]
            if self.fail_after == Some(index) {
                anyhow::bail!("Simulated Java write interruption")
            }
            let permissions = self
                .restore_permissions
                .get(index)
                .cloned()
                .unwrap_or_else(|| {
                    original
                        .as_ref()
                        .and_then(|identity| identity.permissions.clone())
                });
            after.push(
                journal
                    .write(index, change, original.as_ref(), permissions)
                    .await?,
            );
        }
        self.refresh(cx).await?;
        for (change, identity) in self.changes.iter().zip(&after) {
            if let Some(path) = change.new_path.as_deref() {
                disk::check(
                    fs,
                    &self.root.path,
                    path,
                    Some((
                        &change.after,
                        identity.as_ref().context("Missing published file")?,
                    )),
                )
                .await?;
            }
            if change.old_path != change.new_path
                && let Some(old) = change.old_path.as_deref()
            {
                disk::check(fs, &self.root.path, old, None).await?;
            }
        }
        // Compute fine-grained changes away from the UI thread so that existing anchors survive.
        let diffs = self
            .changes
            .iter()
            .filter_map(|change| {
                let path = change.old_path.as_ref()?;
                let document = self.documents.get(path)?;
                change.new_path.as_ref()?;
                (change.before != change.after).then(|| {
                    (
                        path.clone(),
                        document
                            .buffer
                            .read_with(cx, |buffer, cx| buffer.diff(change.after.clone(), cx)),
                    )
                })
            })
            .collect::<Vec<_>>();
        let mut edits = BTreeMap::new();
        for (path, diff) in diffs {
            edits.insert(path, diff.await);
        }
        project.update(cx, |project, cx| self.recheck(project, cx))?;
        self.root.checkout.verify_checkout(fs).await?;
        project.update(cx, |project, cx| {
            self.recheck(project, cx)?;
            let mut updated = Vec::new();
            for (change, identity) in self.changes.iter().zip(&after) {
                let file = if let Some(path) = &change.new_path {
                    let relative = self.root.relative(project, path, cx)?;
                    let entry = self
                        .root
                        .tree
                        .read(cx)
                        .entry_for_path(&relative)
                        .context("Worktree missed a refactored file")?
                        .clone();
                    ensure!(
                        identity
                            .as_ref()
                            .is_some_and(|identity| entry.inode == identity.inode
                                && entry.mtime == Some(identity.mtime)),
                        "Worktree has a different file version"
                    );
                    Some(worktree::File::for_entry(entry, self.root.tree.clone()))
                } else {
                    None
                };
                if let Some(path) = &change.old_path
                    && let Some(document) = self.documents.get(path)
                {
                    let file = match file {
                        Some(file) => file,
                        None => {
                            let mut file =
                                worktree::File::from_dyn(document.buffer.read(cx).file())
                                    .context("Missing original Java document")?
                                    .clone();
                            file.disk_state = language::DiskState::Deleted;
                            file.entry_id = None;
                            Arc::new(file)
                        }
                    };
                    updated.push((document.buffer.clone(), file, edits.remove(path)));
                }
            }
            // No await or fallible step may split the buffer publication. The inverse belongs
            // to the project, not to an individual tab's undo stack.
            for (buffer, file, diff) in updated {
                let mtime = file.disk_state().mtime();
                buffer.update(cx, |buffer, cx| {
                    buffer.set_capability(Capability::ReadWrite, cx);
                    if let Some(diff) = diff {
                        buffer.finalize_last_transaction();
                        if let Some(id) = buffer.apply_diff(diff, cx) {
                            buffer.finalize_last_transaction();
                            buffer.forget_transaction(id);
                        }
                    }
                });
                let saved = mtime.map(|_| buffer.read(cx).version());
                project.buffer_store().update(cx, |store, cx| {
                    store.finish_edit_file(buffer, file, saved, cx)
                });
            }
            project.java_refactoring.generation += 1;
            project.java_refactoring.last = (!self.undo).then(|| {
                Arc::new(History {
                    root: self.root.clone(),
                    title: self.title.clone(),
                    generation: project.java_refactoring.generation,
                    changes: self.changes.clone(),
                    after: after.clone(),
                    permissions: self
                        .before
                        .iter()
                        .map(|value| {
                            value
                                .as_ref()
                                .and_then(|identity| identity.permissions.clone())
                        })
                        .collect(),
                })
            });
            anyhow::Ok(())
        })?;
        Ok(after)
    }

    async fn commit(&self, project: &Entity<Project>, cx: &mut AsyncApp) -> Result<()> {
        project.update(cx, |project, cx| {
            ensure!(
                self.root.project == cx.weak_entity() && !project.java_refactoring.is_busy(),
                "This Java preview no longer belongs to the active project"
            );
            self.validate(project, cx)
        })?;
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        self.check_disk(fs.as_ref()).await?;
        self.root.checkout.verify_checkout(fs.as_ref()).await?;
        project.update(cx, |project, cx| self.reserve(project, cx))?;
        let mut journal = disk::Journal::new(fs.clone(), self.root.path.clone());
        let outcome = match self.publish(project, &mut journal, fs.as_ref(), cx).await {
            Ok(_) => journal
                .finish(&self.changes, &self.before)
                .await
                .context("Java changes saved. Backup cleanup failed"),
            Err(error) => {
                let recovery = journal.rollback(&self.changes, &self.before).await;
                let refresh = self.refresh(cx).await;
                match (recovery, refresh) {
                    (Err(recovery), _) => Err(anyhow::anyhow!("{error}. {recovery}")),
                    (Ok(()), Err(refresh)) => Err(anyhow::anyhow!(
                        "{error}. Restored files but refresh failed: {refresh}"
                    )),
                    (Ok(()), Ok(())) => Err(error),
                }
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
            project.java_refactoring.publication = None;
            cx.notify();
        });
        outcome
    }
}

impl Project {
    pub(crate) fn restore_saved_refactoring(
        &mut self,
        operation: crate::local_history::HistoryOperation,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let tree = operation.tree;
        let prepare = (|| {
            ensure!(
                self.local_history_current(&operation, cx),
                "Local history changed"
            );
            let semantic_state = self.java_semantic_state(tree, None);
            let JavaSemanticState::Ready(version) = semantic_state else {
                anyhow::bail!("Wait for Java project import before refactoring")
            };
            let handle = self
                .worktree_for_id(tree, cx)
                .context("Missing Java worktree")?;
            let server = self
                .lsp_store()
                .update(cx, |store, cx| store.trusted_jdt(version.server, tree, cx))?;
            let root = Root {
                project: cx.weak_entity(),
                id: tree,
                checkout: self
                    .refactoring_revision(tree, cx)
                    .context("Java refactoring needs its original trusted local worktree")?,
                path: handle.read(cx).abs_path(),
                tree: handle,
                server_id: version.server,
                server: Arc::downgrade(&server),
                java: self
                    .java_project(tree)
                    .and_then(|state| state.snapshot())
                    .cloned(),
                semantic_state,
            };
            let mut documents = BTreeMap::new();
            for change in &operation.changes {
                for path in change.old_path.iter().chain(change.new_path.iter()) {
                    let relative = root.relative(self, path, cx)?;
                    if let Some(buffer) = self.get_open_buffer(
                        &ProjectPath {
                            worktree_id: tree,
                            path: relative,
                        },
                        cx,
                    ) {
                        ensure!(
                            change.new_path.as_ref() == Some(path),
                            "Close the file at the restore destination"
                        );
                        let document = Document::capture(self, buffer, version.server, cx);
                        document.check(self, version.server, cx)?;
                        documents.insert(path.clone(), document);
                    }
                }
            }
            anyhow::Ok((root, documents, self.java_refactoring.generation))
        })();
        let fs = self.fs().clone();
        cx.spawn(async move |project, cx| {
            let (root, documents, generation) = prepare?;
            let mut changes = Vec::new();
            let mut identities = Vec::new();
            for change in &operation.changes {
                let identity = if let Some(path) = &change.new_path {
                    let (current, identity) = disk::read(fs.as_ref(), &root.path, path)
                        .await?
                        .context("Local history source disappeared")?;
                    ensure!(
                        current == change.after,
                        "File changed since history preview"
                    );
                    Some(identity)
                } else {
                    None
                };
                identities.push(identity);
                changes.push(Change {
                    old_path: change.new_path.clone(),
                    new_path: change.old_path.clone(),
                    before: change.after.clone(),
                    after: change.before.clone(),
                    edit_count: 1,
                    annotations: Vec::new(),
                });
            }
            let mut preview = JavaPreview::new(
                root,
                i18n::t("Local History").to_string(),
                changes,
                identities,
                generation,
                true,
                cx,
            )
            .await?;
            preview.documents = documents;
            // Capture the transaction identities first, then re-open the original
            // record. Otherwise an identical replacement in between could become
            // the baseline of the write without matching the reviewed file.
            project
                .update(cx, |project, cx| {
                    project.check_local_history(
                        &operation,
                        (0..operation.changes.len()).collect(),
                        cx,
                    )
                })?
                .await?;
            project
                .update(cx, |project, cx| {
                    ensure!(
                        project.local_history_current(&operation, cx),
                        "Local history changed"
                    );
                    preview.validate(project, cx)?;
                    anyhow::Ok(project.apply_java_refactoring(Arc::new(preview), cx))
                })??
                .await
        })
    }

    pub fn apply_java_refactoring(
        &mut self,
        preview: Arc<JavaPreview>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let owner = cx.entity();
        let (send, receive) = futures::channel::oneshot::channel();
        // Once confirmed the project owns the journal, even if the modal or editor is dropped.
        cx.spawn(async move |_, cx| {
            let outcome = preview.commit(&owner, cx).await;
            if outcome.is_ok()
                && !preview.undo
                && !owner.read_with(cx, |project, _| project.fs().is_fake())
            {
                let changes = preview
                    .changes
                    .iter()
                    .map(|change| crate::local_history::HistoryChange {
                        old_path: change.old_path.clone(),
                        new_path: change.new_path.clone(),
                        before: change.before.clone(),
                        after: change.after.clone(),
                    })
                    .collect();
                let recording = owner.update(cx, |project, cx| {
                    project.record_local_history(
                        preview.root.id,
                        crate::local_history::HistorySource::Java,
                        changes,
                        cx,
                    )
                });
                if let Err(error) = recording.await {
                    log::warn!("Could not save Java refactoring history: {error}");
                }
            }
            if let Err(Err(error)) = send.send(outcome) {
                log::error!("Java refactoring ended after its window closed: {error}");
            }
        })
        .detach();
        cx.background_spawn(async move { receive.await.context("Java refactoring interrupted")? })
    }
}
