use super::*;
use collections::HashMap;
use language::{Language, structural::Pattern};
use project::{
    ProjectPath, RefactoringRevision, WorktreeId,
    git_store::{GitStoreEvent, RepositoryEvent},
    trusted_worktrees::TrustedWorktrees,
};

type OriginalFile = dyn Fn(&Entity<Buffer>, &Project, &App) -> bool;

pub(super) struct Inputs {
    revisions: HashMap<WorktreeId, RefactoringRevision>,
    original_file: Box<OriginalFile>,
    open: HashSet<EntityId>,
    subscriptions: Vec<Subscription>,
}

impl Inputs {
    pub(super) fn capture(
        project: &Entity<Project>,
        window: &Window,
        cx: &mut Context<FindDialog>,
    ) -> Self {
        // Capture the persistent trees and live versions before the debounce.
        // The search stream can open a file long after it inspected the path.
        let project = project.read(cx);
        let mut revisions = HashMap::default();
        let mut trees = HashMap::default();
        for tree in project.visible_worktrees(cx) {
            let tree = tree.read(cx);
            if let Some(revision) = project.refactoring_revision(tree.id(), cx) {
                revisions.insert(tree.id(), revision);
                trees.insert(tree.id(), tree.snapshot());
            }
        }
        let documents = project
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|handle| {
                let buffer = handle.read(cx);
                let path = ProjectPath::from_file(buffer.file()?.as_ref(), cx);
                (trees.contains_key(&path.worktree_id)
                    && project.get_open_buffer(&path, cx).as_ref() == Some(&handle))
                .then(|| (path, (handle.entity_id(), buffer.version())))
            })
            .collect::<HashMap<_, _>>();
        let original_file = move |handle: &Entity<Buffer>, project: &Project, cx: &App| {
            let buffer = handle.read(cx);
            let Some(file) = project::File::from_dyn(buffer.file()) else {
                return false;
            };
            let path = ProjectPath::from_file(file, cx);
            let Some(entry) = trees
                .get(&path.worktree_id)
                .and_then(|tree| tree.entry_for_path(&path.path))
            else {
                return false;
            };
            file.project_entry_id() == Some(entry.id)
                && file.disk_state.mtime() == entry.mtime
                && buffer.saved_mtime() == entry.mtime
                && project.entry_for_path(&path, cx) == Some(entry)
                && project.get_open_buffer(&path, cx).as_ref() == Some(handle)
                && match documents.get(&path) {
                    Some((id, version)) => {
                        *id == handle.entity_id() && &buffer.version() == version
                    }
                    None => &buffer.version() == buffer.saved_version(),
                }
        };
        let git = project.git_store().clone();
        let subscription = cx.subscribe_in(&git, window, |dialog, _, event, window, cx| {
            if matches!(
                event,
                GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::HeadChanged, _)
                    | GitStoreEvent::RepositoryAdded
                    | GitStoreEvent::RepositoryRemoved(_)
            ) && !dialog.structural_roots_current(cx)
            {
                dialog.invalidate_structural_results(window, cx);
            }
        });
        Self {
            revisions,
            original_file: Box::new(original_file),
            open: HashSet::default(),
            subscriptions: vec![subscription],
        }
    }

    pub(super) fn was_open(&self, file: &FoundFile) -> bool {
        self.open.contains(&file.buffer.entity_id())
    }

    pub(super) fn current_revision(
        &self,
        root: WorktreeId,
        project: &Project,
        cx: &App,
    ) -> Option<&RefactoringRevision> {
        self.revisions
            .get(&root)
            .filter(|revision| revision.is_current(project, cx))
    }

    fn current(&self, handle: &Entity<Buffer>, project: &Project, cx: &App) -> bool {
        let Some(file) = handle.read(cx).file() else {
            return false;
        };
        self.current_revision(file.worktree_id(cx), project, cx)
            .is_some()
            && (self.original_file)(handle, project, cx)
    }
}

pub(super) fn available(project: &Project, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

pub(super) fn eligible(
    project: &Project,
    buffer: &Buffer,
    language: &Arc<Language>,
    cx: &App,
) -> bool {
    let Some(file) = buffer.file() else {
        return false;
    };
    if !available(project, cx)
        || !file.is_local()
        || file.is_private()
        || file.disk_state().is_deleted()
        || !buffer
            .language()
            .is_some_and(|current| Arc::ptr_eq(current, language))
    {
        return false;
    }
    let path = project::ProjectPath::from_file(file.as_ref(), cx);
    project::symbol_index::can_inspect_source(project, &path, false, cx)
}

impl FindDialog {
    pub(super) fn track_structural_editors(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open = self.open_buffers(cx);
        let Some(inputs) = self.structural_inputs.as_mut() else {
            return;
        };
        inputs.open.extend(open.iter().map(Entity::entity_id));
        inputs.subscriptions.push(cx.subscribe_in(
            &workspace,
            window,
            |dialog, _, event, window, cx| {
                if !matches!(event, workspace::Event::ItemRemoved { .. }) {
                    return;
                }
                if let Some(inputs) = &dialog.structural_inputs {
                    let open = dialog.open_buffers(cx);
                    if dialog
                        .results
                        .files
                        .iter()
                        .any(|file| inputs.was_open(file) && !open.contains(&file.buffer))
                    {
                        dialog.invalidate_structural_results(window, cx);
                    }
                }
            },
        ));
    }

    pub(super) fn watch_structural_file(
        &mut self,
        file: &FoundFile,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.structural_inputs.as_mut() else {
            return;
        };
        let index = self.results.files.len();
        inputs.subscriptions.push(cx.subscribe_in(
            &file.buffer,
            window,
            move |dialog, buffer, event, window, cx| {
                use language::BufferEvent;
                if !matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::ReloadNeeded
                        | BufferEvent::CapabilityChanged
                        | BufferEvent::LanguageChanged(_)
                        | BufferEvent::Reparsed
                ) {
                    return;
                }
                let Some(file) = dialog.results.files.get(index) else {
                    return;
                };
                if file.buffer != *buffer
                    || (dialog.replace
                        && dialog.results.excluded > 0
                        && !dialog
                            .results
                            .hits
                            .iter()
                            .any(|hit| hit.file == index && !hit.excluded))
                {
                    return;
                }
                if matches!(
                    event,
                    BufferEvent::CapabilityChanged
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::LanguageChanged(_)
                ) || !file.current(cx)
                    || !dialog.structural_current(file, cx)
                {
                    dialog.invalidate_structural_results(window, cx);
                }
            },
        ));
    }

    pub(super) fn structural_roots_current(&self, cx: &App) -> bool {
        if self.context != SearchContext::Structural {
            return true;
        }
        let Some(inputs) = &self.structural_inputs else {
            return false;
        };
        let project = self.project.read(cx);
        let mut roots = HashSet::default();
        self.current
            .iter()
            .chain(self.results.files.iter().map(|file| &file.buffer))
            .all(|buffer| {
                buffer.read(cx).file().is_some_and(|file| {
                    let root = file.worktree_id(cx);
                    !roots.insert(root) || inputs.current_revision(root, project, cx).is_some()
                })
            })
    }

    pub(super) fn pattern_input(
        &self,
        cx: &App,
    ) -> anyhow::Result<Option<(Arc<Language>, String)>> {
        if self.context != SearchContext::Structural {
            return Ok(None);
        }
        let message =
            ui::t("Open a trusted source file with a syntax grammar to search its language.");
        let current = self
            .current
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(message))?;
        let buffer = current.read(cx);
        let language = buffer
            .language()
            .filter(|language| language.grammar().is_some())
            .ok_or_else(|| anyhow::anyhow!(message))?
            .clone();
        anyhow::ensure!(
            eligible(self.project.read(cx), buffer, &language, cx),
            message
        );
        anyhow::ensure!(
            self.structural_inputs
                .as_ref()
                .is_some_and(|inputs| inputs.current(current, self.project.read(cx), cx)),
            ui::t("Project or syntax changed. Refresh the search.")
        );
        Ok(Some((language, self.query.read(cx).text(cx))))
    }

    pub(super) fn structural_current(&self, file: &FoundFile, cx: &App) -> bool {
        if self.context != SearchContext::Structural {
            return true;
        }
        let Some(pattern) = self
            .filter
            .as_ref()
            .and_then(|filter| filter.pattern.as_ref())
        else {
            return false;
        };
        let buffer = file.buffer.read(cx);
        self.structural_inputs
            .as_ref()
            .is_some_and(|inputs| inputs.current(&file.buffer, self.project.read(cx), cx))
            && eligible(self.project.read(cx), buffer, pattern.language(), cx)
            && file.snapshot.syntax_update_count() == buffer.snapshot().syntax_update_count()
    }

    pub(super) fn clear_structural_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.context != SearchContext::Structural {
            return;
        }
        self.results = Results::default();
        self.invalidate_structural_results(window, cx);
    }

    pub(super) fn invalidate_structural_results(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirmation_focus.is_focused(window) {
            window.focus(&self.query.focus_handle(cx), cx);
        }
        self.generation += 1;
        self.search = None;
        self.filter = None;
        self.structural_inputs = None;
        self.preview_task = None;
        self.preview.clear(cx);
        self.replacement_preview = None;
        self.cancel_confirmation(cx);
        self.phase = Phase::Invalid;
        self.error = Some(ui::t("Project or syntax changed. Refresh the search.").into());
        cx.notify();
    }

    pub(super) fn title(&self) -> &'static str {
        match (self.context == SearchContext::Structural, self.replace) {
            (true, true) => ui::t("Structural Replace"),
            (true, false) => ui::t("Structural Search"),
            (false, true) => ui::t("Replace in Files"),
            (false, false) => ui::t("Find in Files"),
        }
    }
}

pub(super) fn invalid() -> &'static str {
    ui::t("Use a complete code pattern with a fixed name and captures such as $value$.")
}

pub(super) fn replacement_error() -> &'static str {
    ui::t(
        "The replacement has invalid syntax, unknown captures or overlapping matches. No files were changed.",
    )
}

pub(super) fn find(
    pattern: &Pattern,
    snapshot: &BufferSnapshot,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    pattern
        .matches(snapshot, limit)?
        .into_iter()
        .map(|range| {
            anyhow::ensure!(
                range.start < range.end && range.end <= snapshot.len(),
                invalid()
            );
            Ok(Hit {
                file: 0,
                point: snapshot.offset_to_point(range.start),
                range,
                excluded: false,
            })
        })
        .collect()
}
