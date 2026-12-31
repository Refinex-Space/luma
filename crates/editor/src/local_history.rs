use crate::{Editor, EditorEvent};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ListAlignment, ListState, Role, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity,
    list, uniform_list,
};
use project::{
    Event, PathChange, Project, ProjectItem as _, ProjectPath, WorktreeId,
    local_history::{HistoryChange, HistoryEntry, HistoryOperation, HistorySource},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::SettingsStore;
use std::{
    collections::BTreeSet,
    ops::Range,
    path::{Component, Path},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use ui::{
    Checkbox, KeyBinding, Modal, ModalFooter, ModalHeader, TintColor, Tooltip, WithScrollbar,
    prelude::*,
};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{DismissDecision, ModalView, Toast, Workspace, notifications::NotificationId};

gpui::actions!(
    workspace,
    [
        /// Reviews recent local changes across the current worktree.
        RecentChanges,
    ]
);

pub(crate) fn show(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    let Some(workspace) = editor.workspace() else {
        cx.propagate();
        return;
    };
    let path = editor
        .active_buffer(cx)
        .and_then(|buffer| buffer.read(cx).project_path(cx));
    let editor = cx.weak_entity();
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            open(workspace, Some(editor), path, window, cx);
        });
    });
}

pub(crate) fn recent_changes(
    workspace: &mut Workspace,
    _: &RecentChanges,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace
        .active_item_as::<Editor>(cx)
        .is_some_and(|editor| {
            let editor = editor.read(cx);
            editor.is_focused(window) && editor.marked_text_ranges(cx).is_some()
        })
    {
        cx.propagate();
        return;
    }
    if let Some(mut path) = workspace.active_project_path(cx) {
        path.path = RelPath::empty_arc();
        open(workspace, None, Some(path), window, cx);
        return;
    }
    workspace.with_project_directory(window, cx, |workspace, folder, window, cx| {
        let path = folder.map(|tree| ProjectPath {
            worktree_id: tree.read(cx).id(),
            path: RelPath::empty_arc(),
        });
        open(workspace, None, path, window, cx);
    });
}

pub fn show_for_path(
    workspace: &mut Workspace,
    path: ProjectPath,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open(workspace, None, Some(path), window, cx);
}

fn open(
    workspace: &mut Workspace,
    editor: Option<WeakEntity<Editor>>,
    path: Option<ProjectPath>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let multi = workspace.multi_workspace().and_then(WeakEntity::upgrade);
    if workspace.persistence_suspended()
        || multi
            .as_ref()
            .is_some_and(|host| host.read(cx).workspace().entity_id() != cx.entity_id())
    {
        return;
    }
    let project = workspace.project().clone();
    let tree = path
        .as_ref()
        .and_then(|path| project.read(cx).worktree_for_id(path.worktree_id, cx));
    let (Some(path), Some(tree)) = (path, tree) else {
        workspace.show_toast(
            Toast::new(NotificationId::unique::<LocalHistory>(), restricted()),
            cx,
        );
        return;
    };
    let root = tree.read(cx).abs_path();
    let owner = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let mut dialog = LocalHistory::new(project, owner, editor, path, root, window, cx);
        if let Some(multi) = multi {
            cx.subscribe(
                &multi,
                |dialog, _, event: &workspace::MultiWorkspaceEvent, cx| {
                    if matches!(
                        event,
                        workspace::MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                            | workspace::MultiWorkspaceEvent::WorkspaceRemoved(_)
                    ) && !dialog.host_active(cx)
                    {
                        dialog.leave_host(cx);
                    }
                },
            )
            .detach();
        }
        dialog.refresh(cx);
        dialog
    });
}

#[cfg(feature = "test-support")]
pub struct HistorySnapshot {
    pub scope: ProjectPath,
    pub source: Option<HistorySource>,
    pub entries: usize,
    pub index: usize,
    pub files: usize,
    pub selected_path: Option<String>,
    pub ready: bool,
    pub conflict: bool,
    pub receipt: bool,
    pub error: Option<&'static str>,
    pub focus: FocusHandle,
    pub filter_focus: FocusHandle,
    pub query: String,
    pub empty: bool,
    pub filtering: bool,
    pub identical: bool,
}

#[cfg(feature = "test-support")]
pub fn snapshot(workspace: &Workspace, cx: &App) -> Option<HistorySnapshot> {
    let dialog = workspace.active_modal::<LocalHistory>(cx)?;
    let view = dialog.read(cx);
    Some(HistorySnapshot {
        scope: view.origin.clone(),
        source: view.entries.get(view.entry).map(|entry| entry.source),
        entries: view.entries.len(),
        index: view.entry,
        files: view.selection.rows.len(),
        selected_path: view
            .selection
            .rows
            .get(view.file)
            .map(|file| file.path.clone()),
        ready: view.state == State::Ready && view.request.is_none(),
        conflict: view.selection.rows.iter().any(|row| row.conflict),
        receipt: view.receipt.is_some(),
        error: match view.state {
            State::Error(message) => Some(message),
            _ => None,
        },
        focus: view.focus.clone(),
        filter_focus: view.filter.focus_handle(cx),
        query: view.filter.read(cx).text(cx),
        empty: view.state == State::Empty,
        filtering: view.state == State::Listing && !view.filter.read(cx).is_empty(cx),
        identical: view.identical_file_operation(),
    })
}

#[cfg(feature = "test-support")]
pub fn preview_ready(workspace: &Workspace, cx: &App) -> anyhow::Result<bool> {
    let Some(dialog) = workspace.active_modal::<LocalHistory>(cx) else {
        return Ok(false);
    };
    let view = dialog.read(cx);
    match view.state {
        State::Error(message) => anyhow::bail!("{message}"),
        State::Ready => Ok(view.allowed(Action::Restore)),
        _ => Ok(false),
    }
}

#[cfg(feature = "test-support")]
pub fn confirmation_ready(workspace: &Workspace, cx: &App) -> anyhow::Result<bool> {
    let Some(dialog) = workspace.active_modal::<LocalHistory>(cx) else {
        return Ok(false);
    };
    let view = dialog.read(cx);
    match view.state {
        State::Error(message) => anyhow::bail!("{message}"),
        State::Confirm(action) => Ok(view.allowed(action)),
        _ => Ok(false),
    }
}

fn restricted() -> &'static str {
    ui::t("Local history requires a trusted, local, unshared worktree")
}

fn stale() -> &'static str {
    ui::t("Local history changed. Open the preview again")
}

fn restore_error(error: anyhow::Error) -> &'static str {
    // Filesystem failures may include private paths. Only present fixed project messages.
    match error.to_string().as_str() {
        "The Git branch or commit changed. Request another preview." => {
            ui::t("The Git branch or commit changed. Request another preview.")
        }
        "Cannot verify the Git checkout. Request another preview." => {
            ui::t("Cannot verify the Git checkout. Request another preview.")
        }
        "Local history changed. Open the preview again" => stale(),
        "Local history requires a trusted, local, unshared worktree" => restricted(),
        _ => ui::t("Could not restore these files. Refresh local history to check for conflicts."),
    }
}

fn source_label(source: HistorySource) -> &'static str {
    match source {
        HistorySource::Java => ui::t("Java Refactoring"),
        HistorySource::Replace => ui::t("Replace in Files"),
        HistorySource::Agent => ui::t("Agent"),
        HistorySource::Save => ui::t("Save"),
        HistorySource::Create => ui::t("New file"),
        HistorySource::Rename => ui::t("Rename or move"),
        HistorySource::Delete => ui::t("Delete"),
        HistorySource::Restore => ui::t("Restore"),
    }
}

fn timestamp(milliseconds: u64) -> String {
    let Some(time) = UNIX_EPOCH
        .checked_add(Duration::from_millis(milliseconds))
        .filter(|_| milliseconds <= 253_402_300_799_999)
    else {
        return ui::t("Unknown").to_owned();
    };
    ui::utils::DateTimeType::Local(time.into())
        .to_naive()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    History,
    Files,
    Diff,
}

impl Pane {
    fn title(self) -> &'static str {
        match self {
            Self::History => ui::t("History"),
            Self::Files => ui::t("Files"),
            Self::Diff => ui::t("File Diff"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Restore,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Listing,
    Empty,
    Reading,
    Ready,
    Confirm(Action),
    Working(Action),
    OpeningEditors,
    Error(&'static str),
}

struct Receipt {
    reverse_id: String,
    undone: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestoreKind {
    Edit,
    Create,
    Remove,
    Move,
}

struct FileRow {
    path: String,
    kind: RestoreKind,
    conflict: bool,
}

impl FileRow {
    fn new(root: &Path, change: &HistoryChange, conflict: bool) -> Option<Self> {
        let relative = |path: &Path| {
            let path = path.strip_prefix(root).ok()?;
            if path.as_os_str().is_empty()
                || !path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return None;
            }
            Some(path.to_str()?.to_owned())
        };
        // Restore runs in reverse. A file introduced by the original action
        // will be removed, and a move returns to the original path.
        let (kind, path) = match (change.new_path.as_deref(), change.old_path.as_deref()) {
            (None, Some(original)) => (RestoreKind::Create, relative(original)?),
            (Some(current), None) => (RestoreKind::Remove, relative(current)?),
            (Some(current), Some(original)) if current != original => (
                RestoreKind::Move,
                format!("{} → {}", relative(current)?, relative(original)?),
            ),
            (Some(current), _) => (RestoreKind::Edit, relative(current)?),
            (None, None) => return None,
        };
        Some(Self {
            path,
            kind,
            conflict,
        })
    }

    fn action(&self) -> &'static str {
        match self.kind {
            RestoreKind::Create => ui::t("Create"),
            RestoreKind::Remove => ui::t("Delete"),
            RestoreKind::Move => ui::t("Move"),
            RestoreKind::Edit => ui::t("Restore"),
        }
    }
}

#[derive(Default)]
struct Selection {
    rows: Vec<FileRow>,
    checked: BTreeSet<usize>,
    whole: bool,
    identical: bool,
}

impl Selection {
    fn new(
        root: &Path,
        changes: &[HistoryChange],
        conflicts: &[usize],
        whole: bool,
        cursor: usize,
    ) -> Option<Self> {
        if changes.is_empty() || conflicts.iter().any(|index| *index >= changes.len()) {
            return None;
        }
        let rows = changes
            .iter()
            .enumerate()
            .map(|(index, change)| FileRow::new(root, change, conflicts.contains(&index)))
            .collect::<Option<Vec<_>>>()?;
        let mut selection = Self {
            rows,
            whole,
            identical: whole
                && changes.iter().all(|change| {
                    change.old_path == change.new_path && change.before == change.after
                }),
            ..Default::default()
        };
        if whole {
            selection.checked.extend(0..changes.len());
        } else {
            selection.toggle(cursor);
        }
        Some(selection)
    }

    fn toggle(&mut self, index: usize) {
        if !self.whole
            && self.rows.get(index).is_some_and(|file| !file.conflict)
            && !self.checked.remove(&index)
        {
            self.checked.insert(index);
        }
    }

    fn available(&self) -> usize {
        self.rows.iter().filter(|file| !file.conflict).count()
    }

    fn toggle_all(&mut self) {
        if self.whole {
            return;
        }
        if self.checked.len() == self.available() {
            self.checked.clear();
        } else {
            self.checked.extend(
                self.rows
                    .iter()
                    .enumerate()
                    .filter_map(|(index, file)| (!file.conflict).then_some(index)),
            );
        }
    }

    fn can_restore(&self) -> bool {
        !self.checked.is_empty()
            && (!self.whole || self.checked.len() == self.rows.len())
            && self
                .checked
                .iter()
                .all(|index| self.rows.get(*index).is_some_and(|row| !row.conflict))
    }
}

#[derive(Default)]
struct Diff {
    text: String,
    blocks: Vec<Range<usize>>,
}

impl Diff {
    fn build(change: HistoryChange) -> Self {
        let mut text = language::unified_diff(&change.after, &change.before);
        if change.after.ends_with('\n') != change.before.ends_with('\n') {
            text.push_str(if change.before.ends_with('\n') {
                "\n+ ⏎\n"
            } else {
                "\n- ⏎\n"
            });
        }
        let mut blocks = Vec::new();
        let mut start = 0;
        for (end, _) in text.match_indices('\n').skip(23).step_by(24) {
            blocks.push(start..end + 1);
            start = end + 1;
        }
        if start < text.len() {
            blocks.push(start..text.len());
        }
        Self { text, blocks }
    }
}

struct LocalHistory {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    editor: Option<WeakEntity<Editor>>,
    tree: WorktreeId,
    root: Arc<Path>,
    origin: ProjectPath,
    directory: bool,
    focus: FocusHandle,
    filter: Entity<Editor>,
    pane: Pane,
    state: State,
    entries: Vec<HistoryEntry>,
    unreadable: usize,
    entry: usize,
    operation: Option<HistoryOperation>,
    receipt: Option<Receipt>,
    selection: Selection,
    file: usize,
    diff: Diff,
    history_scroll: UniformListScrollHandle,
    file_scroll: UniformListScrollHandle,
    review_scroll: UniformListScrollHandle,
    review_cursor: usize,
    diff_rows: ListState,
    request: Option<Task<()>>,
    revision: u64,
}

impl LocalHistory {
    fn new(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        editor: Option<WeakEntity<Editor>>,
        origin: ProjectPath,
        root: Arc<Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tree = origin.worktree_id;
        let directory = origin.path.is_empty()
            || project
                .read(cx)
                .entry_for_path(&origin, cx)
                .is_some_and(|entry| entry.is_dir());
        let filter = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_placeholder_text(ui::t("Path or text"), window, cx);
            editor
        });
        cx.subscribe(&filter, |dialog, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) && dialog.can_filter() {
                dialog.load_listing(true, cx);
            }
        })
        .detach();
        let git = project.read(cx).git_store().clone();
        cx.subscribe(
            &git,
            |dialog, _, _: &project::git_store::GitStoreEvent, cx| {
                if dialog.operation.is_some() && !dialog.current(cx) {
                    dialog.invalidate(stale(), cx);
                }
            },
        )
        .detach();
        if let Some(owner) = workspace.upgrade() {
            cx.subscribe(&owner, |dialog, _, event: &workspace::Event, cx| {
                if let workspace::Event::ItemRemoved { item_id } = event
                    && dialog.state != State::Working(Action::Restore)
                    && dialog
                        .editor
                        .as_ref()
                        .is_some_and(|editor| editor.entity_id() == *item_id)
                {
                    dialog.leave_host(cx);
                }
            })
            .detach();
        }
        cx.observe_global::<SettingsStore>(|dialog, cx| dialog.invalidate(stale(), cx))
            .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |dialog, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == dialog.project.read(cx).worktree_store().downgrade()
                {
                    dialog.invalidate(restricted(), cx);
                }
            })
            .detach();
        }
        cx.subscribe(&project, |dialog, _, event: &Event, cx| {
            let changed = match event {
                Event::Closed | Event::RemoteIdChanged(_) | Event::DisconnectedFromHost => {
                    dialog.leave_host(cx);
                    return;
                }
                Event::LocalHistoryChanged(tree) => *tree == dialog.tree,
                Event::WorktreeAdded(_)
                | Event::WorktreeRemoved(_)
                | Event::WorktreePathsChanged { .. } => true,
                Event::BufferEdited { .. } => dialog.operation.is_some() && !dialog.current(cx),
                Event::WorktreeUpdatedEntries(tree, entries) if *tree == dialog.tree => {
                    entries.iter().any(|(path, _, change)| {
                        if *change == PathChange::Loaded {
                            return false;
                        }
                        let absolute = dialog.root.join(path.as_std_path());
                        matches!(path.file_name(), Some(".gitignore" | ".ignore"))
                            || dialog.state == State::Reading
                            || dialog.operation.as_ref().is_some_and(|operation| {
                                operation
                                    .changes
                                    .iter()
                                    .flat_map(|item| item.old_path.iter().chain(&item.new_path))
                                    .any(|candidate| candidate.starts_with(&absolute))
                            })
                    })
                }
                _ => false,
            };
            if changed {
                // Watcher notifications for our own write may arrive after the receipt.
                // Re-read only its exact inverse, never a newer operation at the same path.
                if dialog.receipt.is_some()
                    && matches!(dialog.state, State::Reading | State::Ready)
                    && matches!(
                        event,
                        Event::LocalHistoryChanged(_) | Event::WorktreeUpdatedEntries(..)
                    )
                {
                    dialog.read_receipt(cx);
                } else {
                    dialog.invalidate(stale(), cx);
                }
            }
        })
        .detach();
        Self {
            project,
            workspace,
            editor,
            tree,
            root,
            origin,
            directory,
            focus: cx.focus_handle(),
            filter,
            pane: Pane::History,
            state: State::Listing,
            entries: Vec::new(),
            unreadable: 0,
            entry: 0,
            operation: None,
            receipt: None,
            selection: Selection::default(),
            file: 0,
            diff: Diff::default(),
            history_scroll: UniformListScrollHandle::new(),
            file_scroll: UniformListScrollHandle::new(),
            review_scroll: UniformListScrollHandle::new(),
            review_cursor: 0,
            diff_rows: ListState::new(0, ListAlignment::Top, px(90.)),
            request: None,
            revision: 0,
        }
    }

    fn host_active(&self, cx: &App) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let project = self.project.read(cx);
        let owner = workspace.read(cx);
        owner.project() == &self.project
            && !owner.persistence_suspended()
            && project.is_local()
            && !project.is_shared()
            && !project.is_read_only(cx)
            && owner.multi_workspace().is_none_or(|multi| {
                multi
                    .upgrade()
                    .is_some_and(|multi| multi.read(cx).workspace() == &workspace)
            })
            && self.editor.as_ref().is_none_or(|source| {
                source
                    .upgrade()
                    .is_some_and(|editor| editor.read(cx).workspace().as_ref() == Some(&workspace))
            })
            && project
                .worktree_for_id(self.tree, cx)
                .is_some_and(|handle| handle.read(cx).abs_path() == self.root)
    }

    fn current(&self, cx: &mut App) -> bool {
        self.host_active(cx)
            && self.operation.as_ref().is_some_and(|operation| {
                self.project.update(cx, |project, cx| {
                    project.local_history_current(operation, cx)
                })
            })
    }

    fn working(&self) -> bool {
        matches!(self.state, State::Working(_) | State::OpeningEditors)
    }

    fn leave_host(&mut self, cx: &mut Context<Self>) {
        // Cancel pending preflight when switching projects. Once reserved,
        // disk operations run independently and own their rollback.
        if matches!(
            self.state,
            State::OpeningEditors | State::Working(Action::Restore)
        ) {
            self.state = State::Empty;
        }
        self.invalidate(restricted(), cx);
    }

    fn show_files(&self) -> bool {
        self.directory
            || self
                .entries
                .get(self.entry)
                .is_some_and(|entry| entry.file_count > 1)
    }

    fn compact(&self, window: &Window) -> bool {
        let minimum = if self.show_files() { 56. } else { 42. };
        dialog_width(window) < rems(minimum).to_pixels(window.rem_size())
    }

    fn undoing(&self) -> bool {
        self.receipt.as_ref().map_or_else(
            || self.source() == Some(HistorySource::Restore),
            |receipt| !receipt.undone,
        )
    }

    fn source(&self) -> Option<HistorySource> {
        self.entries.get(self.entry).map(|entry| entry.source)
    }

    fn identical_file_operation(&self) -> bool {
        self.selection.identical && self.source().is_some_and(HistorySource::is_file_operation)
    }

    fn deleting(&self) -> bool {
        self.selection.checked.iter().any(|index| {
            self.selection
                .rows
                .get(*index)
                .is_some_and(|row| row.kind == RestoreKind::Remove)
        })
    }

    fn next_pane(&self, back: bool) -> Pane {
        match (self.pane, back) {
            (Pane::History, true) | (Pane::Files, false) => Pane::Diff,
            (Pane::Files, true) | (Pane::Diff, false) => Pane::History,
            _ if self.show_files() => Pane::Files,
            (Pane::History, false) => Pane::Diff,
            (Pane::Diff, true) => Pane::History,
        }
    }

    fn reset_preview(&mut self) {
        self.request = None;
        self.revision += 1;
        self.operation = None;
        self.selection = Selection::default();
        self.diff = Diff::default();
        self.diff_rows.reset(0);
        self.file = 0;
        self.file_scroll = UniformListScrollHandle::new();
    }

    fn invalidate(&mut self, reason: &'static str, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        self.reset_preview();
        self.receipt = None;
        self.entries.clear();
        self.unreadable = 0;
        self.state = State::Error(reason);
        self.pane = Pane::History;
        cx.notify();
    }

    fn can_filter(&self) -> bool {
        !self.working() && self.receipt.is_none() && !matches!(self.state, State::Confirm(_))
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_listing(false, cx);
    }

    fn load_listing(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if self.working() || matches!(self.state, State::Confirm(_)) {
            return;
        }
        let previous = self.entries.get(self.entry).map(|entry| entry.id.clone());
        self.reset_preview();
        self.receipt = None;
        self.entries.clear();
        self.unreadable = 0;
        self.history_scroll = UniformListScrollHandle::new();
        self.pane = Pane::History;
        self.state = State::Listing;
        self.entry = 0;
        let revision = self.revision;
        let query = self.filter.read(cx).text(cx);
        let filtered = !query.is_empty();
        let project = self.project.clone();
        let scope = self.origin.clone();
        self.request = Some(cx.spawn(async move |dialog, cx| {
            if filtered && debounce {
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
            let request = project.update(cx, |project, cx| {
                project.search_local_history(scope, query, cx)
            });
            let result = request.await;
            dialog
                .update(cx, |dialog, cx| {
                    if dialog.revision != revision {
                        return;
                    }
                    dialog.request = None;
                    if !dialog.host_active(cx) {
                        dialog.leave_host(cx);
                        return;
                    }
                    match result {
                        Ok(listing) => {
                            dialog.unreadable = listing.unreadable;
                            dialog.entries = listing.entries;
                            if dialog.entries.is_empty() {
                                dialog.state = State::Empty;
                            } else {
                                let index = dialog
                                    .entries
                                    .iter()
                                    .position(|entry| Some(&entry.id) == previous.as_ref())
                                    .unwrap_or(0);
                                dialog.read_entry(index, cx);
                            }
                        }
                        Err(error) if filtered && error.to_string() != "Local history requires a trusted, local, unshared worktree" => {
                            dialog.invalidate(ui::t("Could not search local history. Refresh or clear the filter."), cx);
                        }
                        Err(_) => dialog.invalidate(restricted(), cx),
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }

    fn read_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.working() || matches!(self.state, State::Confirm(_)) {
            return;
        }
        let Some(id) = self.entries.get(index).map(|entry| entry.id.clone()) else {
            return;
        };
        self.read_operation(index, id, cx);
    }

    fn read_receipt(&mut self, cx: &mut Context<Self>) {
        let Some(receipt) = self.receipt.as_ref() else {
            return;
        };
        self.entries.clear();
        self.read_operation(0, receipt.reverse_id.clone(), cx);
    }

    fn read_operation(&mut self, index: usize, id: String, cx: &mut Context<Self>) {
        self.reset_preview();
        self.state = State::Reading;
        self.entry = index;
        self.history_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        let revision = self.revision;
        let task = self.project.update(cx, |project, cx| {
            project.read_local_history(self.tree, id.clone(), cx)
        });
        self.request = Some(cx.spawn(async move |dialog, cx| {
            let result = task.await;
            dialog
                .update(cx, |dialog, cx| {
                    if dialog.revision != revision {
                        return;
                    }
                    dialog.request = None;
                    let Ok(operation) = result else {
                        dialog.state = State::Error(if dialog.receipt.is_some() {
                            ui::t("Saved to disk. The reverse change could not be previewed. Refresh local history.")
                        } else {
                            ui::t("Could not preview this local history record")
                        });
                        dialog.pane = Pane::History;
                        cx.notify();
                        return;
                    };
                    let entry = &operation.entry;
                    let expected = if let Some(receipt) = &dialog.receipt {
                        entry.source == HistorySource::Restore && receipt.reverse_id == id
                    } else {
                        dialog.entries.get(index) == Some(entry)
                    };
                    if !expected || !dialog.host_active(cx) || operation.tree != dialog.tree
                        || entry.id != id
                        || operation.changes.len() != entry.file_count
                        || entry.saved != entry.source.is_saved()
                    {
                        dialog.invalidate(stale(), cx);
                        return;
                    }
                    let origin = dialog.root.join(dialog.origin.path.as_std_path());
                    let cursor = operation
                        .changes
                        .iter()
                        .position(|change| {
                            change.new_path.iter().chain(&change.old_path).any(|path| {
                                path == &origin || (dialog.directory && path.starts_with(&origin))
                            })
                        })
                        .unwrap_or(0);
                    let Some(selection) = Selection::new(
                        &dialog.root,
                        &operation.changes,
                        &operation.conflicts,
                        entry.saved,
                        cursor,
                    ) else {
                        dialog.invalidate(stale(), cx);
                        return;
                    };
                    if dialog.receipt.is_some() {
                        dialog.entries = vec![entry.clone()];
                        dialog.pane = if entry.file_count > 1 { Pane::Files } else { Pane::Diff };
                    }
                    dialog.selection = selection;
                    dialog.operation = Some(operation);
                    dialog.state = State::Ready;
                    dialog.preview_file(cursor, cx);
                })
                .log_err();
        }));
        cx.notify();
    }

    fn preview_file(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.state != State::Ready {
            return;
        }
        if !self.current(cx) {
            self.invalidate(stale(), cx);
            return;
        }
        let Some(change) = self
            .operation
            .as_ref()
            .and_then(|operation| operation.changes.get(index))
            .cloned()
        else {
            return;
        };
        self.file = index;
        self.file_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        self.revision += 1;
        let revision = self.revision;
        self.diff = Diff::default();
        self.diff_rows.reset(0);
        let diff = cx.background_spawn(async move { Diff::build(change) });
        self.request = Some(cx.spawn(async move |dialog, cx| {
            let diff = diff.await;
            dialog
                .update(cx, |dialog, cx| {
                    if dialog.revision != revision {
                        return;
                    }
                    if !dialog.current(cx) {
                        dialog.invalidate(stale(), cx);
                        return;
                    }
                    dialog.request = None;
                    dialog
                        .diff_rows
                        .reset_with_uniform_height(diff.blocks.len(), px(440.));
                    dialog.diff = diff;
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

impl LocalHistory {
    fn allowed(&self, action: Action) -> bool {
        self.request.is_none()
            && !self.working()
            && match action {
                Action::Restore => {
                    self.operation.is_some()
                        && self.selection.can_restore()
                        && !self.identical_file_operation()
                }
                Action::Clear => !self.entries.is_empty() || self.unreadable > 0,
            }
    }

    fn review(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allowed(action) || matches!(self.state, State::Confirm(_)) {
            return;
        }
        if !self.host_active(cx) || (action == Action::Restore && !self.current(cx)) {
            self.invalidate(stale(), cx);
            return;
        }
        self.state = State::Confirm(action);
        self.review_cursor = 0;
        self.review_scroll = UniformListScrollHandle::new();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let State::Confirm(action) = self.state else {
            return;
        };
        if !self.allowed(action)
            || !self.host_active(cx)
            || (action == Action::Restore && !self.current(cx))
        {
            self.invalidate(stale(), cx);
            return;
        }
        enum Request {
            Clear(Task<anyhow::Result<()>>),
            Disk(Task<anyhow::Result<String>>),
            Transaction(Task<anyhow::Result<project::ProjectTransaction>>),
        }
        let undoing = self.undoing();
        let opening_editors = action == Action::Restore && !self.selection.whole;
        let request = match action {
            Action::Clear => Request::Clear(
                self.project
                    .update(cx, |project, cx| project.clear_local_history(self.tree, cx)),
            ),
            Action::Restore => {
                let Some(operation) = self.operation.take() else {
                    return;
                };
                self.project.update(cx, |project, cx| {
                    if operation.entry.source.is_file_operation() {
                        Request::Disk(project.restore_file_history(operation, cx))
                    } else {
                        let selected = self.selection.checked.iter().copied().collect();
                        Request::Transaction(project.restore_local_history(operation, selected, cx))
                    }
                })
            }
        };
        self.reset_preview();
        self.receipt = None;
        self.entries.clear();
        self.unreadable = 0;
        self.state = if opening_editors {
            State::OpeningEditors
        } else {
            State::Working(action)
        };
        self.focus.focus(window, cx);
        let workspace = self.workspace.clone();
        let editor = self.editor.clone();
        // The modal owns the preflight. Destroying its host must cancel a
        // pending restore rather than leave unattached dirty buffers.
        self.request = Some(cx.spawn_in(window, async move |dialog, cx| {
            let outcome = match request {
                Request::Clear(task) => task
                    .await
                    .map(|_| None)
                    .map_err(|_| ui::t("Could not clear local history")),
                Request::Disk(task) => task
                    .await
                    .map(|reverse_id| {
                        Some(Receipt {
                            reverse_id,
                            undone: undoing,
                        })
                    })
                    .map_err(restore_error),
                Request::Transaction(task) => match task.await {
                    Ok(transaction) if transaction.0.is_empty() => Ok(None),
                    Ok(transaction) => Editor::open_transaction_in_workspace(
                        editor.as_ref(),
                        workspace,
                        transaction,
                        ui::t("Local History").to_owned(),
                        cx,
                    )
                    .await
                    .map(|_| None)
                    .map_err(|_| ui::t("Could not open the restored files")),
                    Err(error) => Err(restore_error(error)),
                },
            };
            dialog
                .update(cx, |dialog, cx| {
                    dialog.request = None;
                    dialog.state = State::Empty;
                    match outcome {
                        Ok(Some(receipt)) => {
                            // Removing or moving the source file can also close its editor.
                            dialog.editor = None;
                            if !dialog.host_active(cx) {
                                dialog.leave_host(cx);
                                return;
                            }
                            dialog.receipt = Some(receipt);
                            dialog.read_receipt(cx);
                        }
                        Ok(None) if action == Action::Restore => cx.emit(DismissEvent),
                        Ok(None) => {
                            dialog.pane = Pane::History;
                            cx.notify();
                        }
                        Err(message) => dialog.invalidate(message, cx),
                    }
                })
                .log_err();
        }));
        cx.notify();
    }

    fn focus_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pane = Pane::History;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_filter()
            && (self.filter.focus_handle(cx).is_focused(window)
                || !self.filter.read(cx).is_empty(cx))
        {
            if self.filter.read(cx).marked_text_ranges(cx).is_some() {
                cx.propagate();
                return;
            }
            if !self.filter.read(cx).is_empty(cx) {
                self.filter
                    .update(cx, |editor, cx| editor.clear(window, cx));
            }
            self.focus_history(window, cx);
            return;
        }
        self.dismiss(window, cx);
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        if let State::Confirm(_) = self.state {
            self.state = if self.operation.is_some() {
                State::Ready
            } else if self.entries.is_empty() {
                State::Empty
            } else {
                State::Error(ui::t("Could not preview this local history record"))
            };
            self.focus.focus(window, cx);
            cx.notify();
        } else {
            cx.emit(DismissEvent);
        }
    }

    fn set_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state, State::Ready | State::Reading | State::Error(_)) {
            return;
        }
        if pane == Pane::History || self.operation.is_some() || self.state == State::Reading {
            self.pane = if pane == Pane::Files && !self.show_files() {
                Pane::Diff
            } else {
                pane
            };
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter.focus_handle(cx).is_focused(window) {
            if self.filter.read(cx).marked_text_ranges(cx).is_some() {
                cx.propagate();
            } else {
                self.focus_history(window, cx);
            }
            return;
        }
        if self.state != State::Ready {
            return;
        }
        match self.pane {
            Pane::History | Pane::Files => self.set_pane(self.next_pane(false), window, cx),
            Pane::Diff => self.review(Action::Restore, window, cx),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if self.working() || modifiers.alt {
            return;
        }
        let editing = self.filter.focus_handle(cx).is_focused(window);
        if editing && self.filter.read(cx).marked_text_ranges(cx).is_some() {
            return;
        }
        if key == "f"
            && (modifiers.platform || modifiers.control)
            && !modifiers.shift
            && self.can_filter()
        {
            self.filter.update(cx, |editor, cx| {
                editor.focus_handle(cx).focus(window, cx);
                editor.select_all(&Default::default(), window, cx);
            });
            cx.stop_propagation();
            return;
        }
        if editing {
            match key {
                "escape" => self.cancel(window, cx),
                "enter" | "tab" | "up" | "down" if !modifiers.control && !modifiers.platform => {
                    self.focus_history(window, cx);
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if !self.focus.is_focused(window) {
            return;
        }
        let next = |current: usize, len: usize| {
            let last = len.saturating_sub(1);
            match key {
                "up" => current.saturating_sub(1),
                "down" => (current + 1).min(last),
                "home" => 0,
                "end" => last,
                "pageup" => current.saturating_sub(8),
                _ => (current + 8).min(last),
            }
        };
        if key == "escape" {
            self.cancel(window, cx);
        } else if modifiers.control || modifiers.platform {
            match key {
                "a" if self.pane == Pane::Files && self.state == State::Ready => {
                    self.selection.toggle_all()
                }
                "enter" => self.apply(window, cx),
                _ => return,
            }
        } else if matches!(self.state, State::Confirm(_)) {
            if self.state != State::Confirm(Action::Restore)
                || !matches!(key, "up" | "down" | "home" | "end" | "pageup" | "pagedown")
            {
                return;
            }
            self.review_cursor = next(self.review_cursor, self.selection.checked.len());
            self.review_scroll
                .scroll_to_item(self.review_cursor, ScrollStrategy::Nearest);
        } else {
            match key {
                "enter" => self.confirm(window, cx),
                "r" => self.review(Action::Restore, window, cx),
                "delete" | "backspace" if self.pane == Pane::History => {
                    self.review(Action::Clear, window, cx)
                }
                "f5" => self.refresh(cx),
                "left" | "right" | "tab" => {
                    let back = key == "left" || (key == "tab" && modifiers.shift);
                    self.set_pane(self.next_pane(back), window, cx);
                }
                "space" if self.pane == Pane::Files => self.selection.toggle(self.file),
                "up" | "down" | "home" | "end" | "pageup" | "pagedown" => match self.pane {
                    Pane::History => {
                        let index = next(self.entry, self.entries.len());
                        if index != self.entry {
                            self.read_entry(index, cx);
                        }
                    }
                    Pane::Files => {
                        let index = next(self.file, self.selection.rows.len());
                        if index != self.file {
                            self.preview_file(index, cx);
                        }
                    }
                    Pane::Diff => {
                        let page =
                            (self.diff_rows.viewport_bounds().size.height - px(24.)).max(px(24.));
                        match key {
                            "up" => self.diff_rows.scroll_by(px(-22.)),
                            "down" => self.diff_rows.scroll_by(px(22.)),
                            "home" => self.diff_rows.scroll_to(Default::default()),
                            "end" => self.diff_rows.scroll_to_end(),
                            "pageup" => self.diff_rows.scroll_by(-page),
                            _ => self.diff_rows.scroll_by(page),
                        }
                    }
                },
                _ => return,
            }
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl EventEmitter<DismissEvent> for LocalHistory {}

impl Focusable for LocalHistory {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ModalView for LocalHistory {
    fn fade_out_background(&self) -> bool {
        true
    }

    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        if self.working() {
            DismissDecision::Pending
        } else {
            self.reset_preview();
            DismissDecision::Dismiss(true)
        }
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

fn message(icon: IconName, text: &'static str, color: Color) -> Div {
    v_flex()
        .size_full()
        .justify_center()
        .items_center()
        .gap_2()
        .p_3()
        .child(Icon::new(icon).color(color))
        .child(small(text).color(color).text_center())
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tab_index(0_isize)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn dialog_width(window: &Window) -> Pixels {
    px(1140.).min(window.viewport_size().width * 0.94)
}

impl LocalHistory {
    fn entry_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let entry = self.entries.get(index)?;
        let title = source_label(entry.source);
        let date = timestamp(entry.timestamp);
        let saved = if entry.saved {
            ui::t("Saved")
        } else {
            ui::t("Unsaved")
        };
        let description = format!(
            "{} · {title} · {date} · {saved} · {} {}",
            entry.primary_path,
            ui::t("Files"),
            entry.file_count
        );
        let icon = match entry.source {
            HistorySource::Java => IconName::Code,
            HistorySource::Replace => IconName::Replace,
            HistorySource::Agent => IconName::AgentTask,
            HistorySource::Save => IconName::FileDiff,
            HistorySource::Create => IconName::FileAdd,
            HistorySource::Rename => IconName::ArrowRightLeft,
            HistorySource::Delete => IconName::Trash,
            HistorySource::Restore => IconName::RotateCcw,
        };
        let selected = self.entry == index;
        let colors = cx.theme().colors();
        let id = entry.id.clone();
        Some(
            v_flex()
                .id(("history-record", index))
                .debug_selector(move || format!("history-record-{index}"))
                .role(Role::ListBoxOption)
                .aria_selected(selected)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .w_full()
                .min_w_0()
                .h_12()
                .justify_center()
                .px_2()
                .gap_0p5()
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(colors.element_selected)
                        .when(self.pane == Pane::History, |row| {
                            row.aria_active_descendant()
                        })
                })
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.element_hover))
                })
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                        .map(|line| {
                            if self.directory {
                                line.child(
                                    small(entry.primary_path.clone())
                                        .weight(FontWeight::MEDIUM)
                                        .truncate_start()
                                        .flex_1(),
                                )
                                .child(small(title).color(Color::Muted).flex_none())
                            } else {
                                line.child(
                                    small(title).weight(FontWeight::MEDIUM).truncate().flex_1(),
                                )
                            }
                        })
                        .when(entry.file_count > 1, |line| {
                            line.child(
                                small(entry.file_count.to_string())
                                    .color(Color::Muted)
                                    .flex_none(),
                            )
                        }),
                )
                .child(small(date).color(Color::Muted).truncate())
                .on_click(cx.listener(move |dialog, _, window, cx| {
                    if dialog.entries.get(index).is_none_or(|entry| entry.id != id) {
                        return;
                    }
                    if dialog.entry != index || dialog.state != State::Ready {
                        dialog.read_entry(index, cx);
                    }
                    dialog.set_pane(
                        if dialog.compact(window) {
                            Pane::Files
                        } else {
                            Pane::History
                        },
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        )
    }

    fn file_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let file = self.selection.rows.get(index)?;
        let selected = self.file == index;
        let checked = self.selection.checked.contains(&index);
        let colors = cx.theme().colors();
        let description = format!("{} · {}", file.action(), file.path);
        let label = if file.conflict {
            format!("{} · {description}", ui::t("Conflicts"))
        } else {
            description
        };
        let (folder, name) = if file.kind == RestoreKind::Move {
            ("", file.path.as_str())
        } else {
            file.path
                .rsplit_once(['/', '\\'])
                .unwrap_or(("", &file.path))
        };
        let revision = self.revision;
        Some(
            h_flex()
                .id(("history-file", index))
                .debug_selector(move || format!("history-file-{index}"))
                .role(Role::ListBoxOption)
                .aria_label(label.clone())
                .aria_selected(selected)
                .aria_toggled(if checked {
                    gpui::Toggled::True
                } else {
                    gpui::Toggled::False
                })
                .tooltip(Tooltip::text(label))
                .w_full()
                .min_w_0()
                .h_12()
                .px_2()
                .gap_1p5()
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(colors.element_selected)
                        .when(self.pane == Pane::Files, |row| row.aria_active_descendant())
                })
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.element_hover))
                })
                .when(!self.selection.whole, |row| {
                    row.child(
                        Checkbox::new(("history-check", index), checked.into())
                            .disabled(file.conflict)
                            .on_click(cx.listener(move |dialog, _, window, cx| {
                                cx.stop_propagation();
                                if dialog.state != State::Ready || dialog.revision != revision {
                                    return;
                                }
                                dialog.selection.toggle(index);
                                dialog.set_pane(Pane::Files, window, cx);
                            })),
                    )
                })
                .when(self.selection.whole, |row| {
                    row.child(
                        Icon::new(match file.kind {
                            RestoreKind::Edit => IconName::FileDiff,
                            RestoreKind::Create => IconName::FileAdd,
                            RestoreKind::Remove => IconName::Trash,
                            RestoreKind::Move => IconName::ArrowRightLeft,
                        })
                        .size(IconSize::Small)
                        .color(if file.kind == RestoreKind::Remove {
                            Color::Deleted
                        } else {
                            Color::Muted
                        }),
                    )
                })
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .child(small(name.to_owned()).truncate_middle())
                        .when(!folder.is_empty(), |text| {
                            text.child(
                                small(folder.to_owned())
                                    .color(Color::Muted)
                                    .truncate_start(),
                            )
                        }),
                )
                .when(file.conflict, |row| {
                    row.child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                })
                .on_click(
                    cx.listener(move |dialog, click: &gpui::ClickEvent, window, cx| {
                        if dialog.state != State::Ready || dialog.revision != revision {
                            return;
                        }
                        if dialog.file != index {
                            dialog.preview_file(index, cx);
                        }
                        dialog.set_pane(
                            if dialog.compact(window) || click.click_count() > 1 {
                                Pane::Diff
                            } else {
                                Pane::Files
                            },
                            window,
                            cx,
                        );
                    }),
                )
                .into_any_element(),
        )
    }

    fn diff_row(&self, index: usize, cx: &App) -> AnyElement {
        let Some(chunk) = self
            .diff
            .blocks
            .get(index)
            .and_then(|range| self.diff.text.get(range.clone()))
        else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        v_flex()
            .w_full()
            .font_buffer(cx)
            .text_ui_sm(cx)
            .whitespace_normal()
            .children(chunk.lines().map(|line| {
                let row = div().w_full().px_2().min_h_5();
                match line.as_bytes().first() {
                    Some(b'+') => row.bg(theme.status().created.opacity(0.16)),
                    Some(b'-') => row.bg(theme.status().deleted.opacity(0.16)),
                    Some(b'@') => row
                        .bg(theme.colors().element_background)
                        .text_color(theme.colors().text_accent),
                    _ => row,
                }
                .child(line.replace('\t', "    "))
            }))
            .into_any_element()
    }

    fn pane_header(&self, pane: Pane, cx: &Context<Self>) -> Div {
        let color = if self.pane == pane {
            Color::Accent
        } else {
            Color::Default
        };
        let mut header = h_flex()
            .w_full()
            .h_8()
            .min_w_0()
            .px_2()
            .gap_1p5()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                small(pane.title())
                    .weight(FontWeight::SEMIBOLD)
                    .color(color)
                    .flex_none(),
            );
        match pane {
            Pane::History if self.receipt.is_some() => header,
            Pane::History => {
                header.child(small(self.entries.len().to_string()).color(Color::Muted))
            }
            Pane::Files => {
                let available = self.selection.available();
                let selected = self.selection.checked.len();
                header = header.child(
                    small(format!("{selected} / {}", self.selection.rows.len()))
                        .color(Color::Muted),
                );
                if !self.selection.whole && available > 0 {
                    let label = if available == selected {
                        ui::t("Deselect all")
                    } else {
                        ui::t("Select all")
                    };
                    header = header.child(div().flex_1()).child(
                        Button::new("history-select-all", label)
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .on_click(cx.listener(|dialog, _, window, cx| {
                                if dialog.state == State::Ready {
                                    dialog.selection.toggle_all();
                                    dialog.set_pane(Pane::Files, window, cx);
                                }
                            })),
                    );
                }
                header
            }
            Pane::Diff => header.when_some(self.selection.rows.get(self.file), |header, file| {
                header.child(
                    div()
                        .id("history-file-path")
                        .flex_1()
                        .min_w_0()
                        .tooltip(Tooltip::text(file.path.clone()))
                        .child(
                            small(file.path.clone())
                                .color(Color::Muted)
                                .truncate_start(),
                        ),
                )
            }),
        }
    }

    fn pane_content(&self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if pane == Pane::History && self.entries.is_empty() {
            let status = ui::t("Loading local history…");
            let placeholder = cx.theme().colors().element_background;
            return v_flex()
                .id("history-loading")
                .role(Role::Status)
                .aria_label(status)
                .size_full()
                .overflow_hidden()
                .child(
                    h_flex()
                        .h_12()
                        .gap_1p5()
                        .px_2()
                        .flex_none()
                        .child(ui::SpinnerLabel::new())
                        .child(small(status).color(Color::Muted).truncate()),
                )
                .children((0..4).map(|_| {
                    v_flex()
                        .h_12()
                        .justify_center()
                        .gap_1p5()
                        .px_2()
                        .flex_none()
                        .child(div().w(relative(0.56)).h_2().rounded_sm().bg(placeholder))
                        .child(div().w(relative(0.82)).h_2().rounded_sm().bg(placeholder))
                }))
                .into_any_element();
        }
        if pane != Pane::History && self.state != State::Ready {
            return match self.state {
                State::Error(error) => message(IconName::Warning, error, Color::Error),
                _ => message(IconName::Clock, ui::t("Loading…"), Color::Muted),
            }
            .into_any_element();
        }
        let area = div().flex_1().w_full().min_h_0().overflow_hidden();
        match pane {
            Pane::History => area
                .id("history-records")
                .role(Role::ListBox)
                .aria_label(Pane::History.title())
                .child(
                    uniform_list(
                        "history-records-list",
                        self.entries.len(),
                        cx.processor(|dialog, range: Range<usize>, _, cx| {
                            range
                                .filter_map(|index| dialog.entry_row(index, cx))
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.history_scroll)
                    .size_full(),
                )
                .vertical_scrollbar_for(&self.history_scroll, window, cx)
                .into_any_element(),
            Pane::Files => area
                .id("history-files")
                .role(Role::ListBox)
                .aria_label(Pane::Files.title())
                .child(
                    uniform_list(
                        "history-files-list",
                        self.selection.rows.len(),
                        cx.processor(|dialog, range: Range<usize>, _, cx| {
                            range
                                .filter_map(|index| dialog.file_row(index, cx))
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.file_scroll)
                    .size_full(),
                )
                .vertical_scrollbar_for(&self.file_scroll, window, cx)
                .into_any_element(),
            Pane::Diff => {
                let file = self.selection.rows.get(self.file);
                let mut preview = v_flex()
                    .id("history-diff")
                    .debug_selector(|| "history-diff".into())
                    .role(Role::Region)
                    .aria_label(file.map_or_else(
                        || Pane::Diff.title().to_owned(),
                        |file| {
                            format!("{} · {} · {}", Pane::Diff.title(), file.action(), file.path)
                        },
                    ))
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(cx.theme().colors().editor_background)
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|dialog, _, window, cx| {
                            dialog.set_pane(Pane::Diff, window, cx)
                        }),
                    );
                let title = match file {
                    Some(file) if file.conflict && file.kind == RestoreKind::Create => {
                        ui::t("The original path is occupied or has changed.")
                    }
                    Some(file) if file.conflict => ui::t("The file changed after this operation"),
                    Some(file) if file.kind == RestoreKind::Create => ui::t("Recreate file"),
                    Some(file) if file.kind == RestoreKind::Remove => ui::t("Delete file"),
                    Some(file) if file.kind == RestoreKind::Move => ui::t("Move file back"),
                    _ if self.undoing() => ui::t("Current → Before restore"),
                    _ => ui::t("Current → Restored"),
                };
                preview = preview.child(h_flex().px_2().py_1().w_full().flex_none().child(
                    small(title).color(if file.is_some_and(|file| file.conflict) {
                        Color::Warning
                    } else {
                        Color::Muted
                    }),
                ));
                if self.request.is_some() {
                    preview
                        .child(message(IconName::Clock, ui::t("Loading…"), Color::Muted))
                        .into_any_element()
                } else if self.diff.blocks.is_empty() {
                    preview
                        .child(message(
                            IconName::File,
                            ui::t("No text changes"),
                            Color::Muted,
                        ))
                        .into_any_element()
                } else {
                    let rows = list(
                        self.diff_rows.clone(),
                        cx.processor(|dialog, index, _, cx| dialog.diff_row(index, cx)),
                    );
                    preview
                        .child(area.child(rows.size_full()).vertical_scrollbar_for(
                            &self.diff_rows,
                            window,
                            cx,
                        ))
                        .into_any_element()
                }
            }
        }
    }

    fn panes(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let compact = self.compact(window);
        let colors = cx.theme().colors();
        let mut body = h_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(colors.border_variant);
        for pane in [Pane::History, Pane::Files, Pane::Diff] {
            if (compact && pane != self.pane) || (pane == Pane::Files && !self.show_files()) {
                continue;
            }
            let section = v_flex()
                .h_full()
                .min_w_0()
                .overflow_hidden()
                .when(compact || pane == Pane::Diff, |view| view.flex_1())
                .when(!compact && pane != Pane::Diff, |view| {
                    view.w(relative(if !self.show_files() {
                        0.30
                    } else if pane == Pane::History {
                        0.22
                    } else {
                        0.26
                    }))
                    .flex_none()
                    .border_r_1()
                    .border_color(cx.theme().colors().border_variant)
                })
                .child(self.pane_header(pane, cx))
                .child(self.pane_content(pane, window, cx));
            body = body.child(section);
        }
        body
    }

    fn filter_field(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let focus = self.filter.focus_handle(cx).tab_index(0).tab_stop(true);
        let text = self.filter.read(cx).text(cx);
        h_flex()
            .id("history-filter")
            .debug_selector(|| "history-filter".into())
            .role(Role::TextInput)
            .aria_label(ui::t("Filter history by file path or text"))
            .aria_value(text.clone())
            .on_a11y_action(gpui::AccessibleAction::SetValue, {
                let filter = self.filter.clone();
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::Value(value)) = data {
                        filter.update(cx, |editor, cx| {
                            editor.set_text(value.to_string(), window, cx)
                        });
                    }
                }
            })
            .track_focus(&focus)
            .flex_1()
            .min_w_0()
            .h_7()
            .px_1p5()
            .gap_1()
            .border_1()
            .rounded_md()
            .border_color(colors.border_variant)
            .bg(colors.editor_background)
            .focus(|style| style.border_color(colors.border_focused))
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(self.filter.clone()),
            )
            .when(!text.is_empty(), |field| {
                field.child(
                    icon_button(
                        "history-clear-filter",
                        IconName::Close,
                        ui::t("Clear search"),
                    )
                    .on_click(cx.listener(|dialog, _, window, cx| {
                        dialog
                            .filter
                            .update(cx, |editor, cx| editor.clear(window, cx));
                        dialog.filter.focus_handle(cx).focus(window, cx);
                    })),
                )
            })
    }

    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let mut bar = h_flex().gap_1().min_w_0().w_full().flex_none();
        if self.compact(window) {
            for (index, pane) in [Pane::History, Pane::Files, Pane::Diff]
                .into_iter()
                .enumerate()
            {
                if pane == Pane::Files && !self.show_files() {
                    continue;
                }
                bar = bar.child(
                    Button::new(("history-tab", index), pane.title())
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .toggle_state(self.pane == pane)
                        .disabled(pane != Pane::History && self.operation.is_none())
                        .on_click(cx.listener(move |dialog, _, window, cx| {
                            dialog.set_pane(pane, window, cx)
                        })),
                );
            }
        } else if let Some(entry) = self.entries.get(self.entry) {
            bar = bar
                .child(Label::new(source_label(entry.source)).weight(FontWeight::MEDIUM))
                .child(small(timestamp(entry.timestamp)).color(Color::Muted))
                .child(
                    small(if entry.saved {
                        ui::t("Saved")
                    } else {
                        ui::t("Unsaved")
                    })
                    .color(Color::Muted),
                );
        }
        bar.when(!self.compact(window) || !self.can_filter(), |bar| {
            bar.child(div().flex_1())
        })
        .when(self.can_filter(), |bar| bar.child(self.filter_field(cx)))
        .child(
            icon_button("refresh-history", IconName::RotateCw, ui::t("Refresh"))
                .disabled(self.state == State::Listing)
                .on_click(cx.listener(|dialog, _, window, cx| {
                    dialog.focus.focus(window, cx);
                    dialog.refresh(cx);
                })),
        )
        .child(
            icon_button(
                "clear-history",
                IconName::Trash,
                ui::t("Clear worktree history"),
            )
            .disabled(!self.allowed(Action::Clear))
            .on_click(
                cx.listener(|dialog, _, window, cx| dialog.review(Action::Clear, window, cx)),
            ),
        )
    }

    fn confirmation_text(&self, action: Action) -> (&'static str, &'static str) {
        match action {
            Action::Clear => (
                ui::t("Clear all local history for this worktree?"),
                ui::t("This cannot be undone. Project files will not change."),
            ),
            Action::Restore if self.source() == Some(HistorySource::Java) => (
                ui::t("Restore and save this entire Java refactoring?"),
                ui::t("All listed file operations will be applied."),
            ),
            Action::Restore if self.undoing() => (
                ui::t("Undo this restore?"),
                ui::t("All listed changes will be saved to disk."),
            ),
            Action::Restore if self.selection.whole => (
                ui::t("Restore all listed files?"),
                ui::t("Changes will be saved to disk."),
            ),
            Action::Restore => (
                ui::t("Restore the selected files to their editors?"),
                ui::t("Review the changes before saving."),
            ),
        }
    }

    fn confirmation(&self, action: Action, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (title, detail) = self.confirmation_text(action);
        let content = v_flex()
            .debug_selector(|| "history-confirmation".into())
            .w_full()
            .min_h_0()
            .flex_1()
            .py_2()
            .gap_2()
            .child(
                h_flex()
                    .id("history-confirmation-title")
                    .debug_selector(|| "history-confirmation-title".into())
                    .role(Role::Alert)
                    .aria_label(format!("{title} {detail}"))
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .flex_none()
                    .child(
                        Icon::new(if action == Action::Clear || self.deleting() {
                            IconName::Trash
                        } else {
                            IconName::RotateCcw
                        })
                        .color(Color::Warning),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .whitespace_normal()
                            .child(Label::new(title).weight(FontWeight::MEDIUM))
                            .child(small(detail).color(Color::Muted)),
                    ),
            )
            .when(action == Action::Restore && self.deleting(), |content| {
                content.child(
                    small(ui::t(
                        "Files marked for deletion will be removed from disk.",
                    ))
                    .color(Color::Deleted),
                )
            });
        if action == Action::Clear {
            let root = self.root.to_string_lossy().into_owned();
            return content.child(
                div()
                    .id("history-clear-worktree")
                    .debug_selector(|| "history-clear-worktree".into())
                    .role(Role::Label)
                    .aria_label(root.clone())
                    .tooltip(Tooltip::text(root.clone()))
                    .child(small(root).buffer_font(cx).truncate_start()),
            );
        }
        let paths = uniform_list(
            "history-review-list",
            self.selection.checked.len(),
            cx.processor(|dialog, range: Range<usize>, _, cx| {
                range
                    .filter_map(|offset| {
                        let index = *dialog.selection.checked.iter().nth(offset)?;
                        let file = dialog.selection.rows.get(index)?;
                        let selected = dialog.review_cursor == offset;
                        Some(
                            h_flex()
                                .id(("history-review", index))
                                .role(Role::ListBoxOption)
                                .aria_label(format!("{} · {}", file.action(), file.path))
                                .aria_selected(selected)
                                .when(selected, |row| {
                                    row.aria_active_descendant()
                                        .bg(cx.theme().colors().element_selected)
                                })
                                .w_full()
                                .min_w_0()
                                .h_7()
                                .px_2()
                                .gap_2()
                                .tooltip(Tooltip::text(file.path.clone()))
                                .child(
                                    small(file.action())
                                        .color(if file.kind == RestoreKind::Remove {
                                            Color::Deleted
                                        } else {
                                            Color::Accent
                                        })
                                        .flex_none(),
                                )
                                .child(small(file.path.clone()).buffer_font(cx).truncate_start()),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.review_scroll)
        .size_full();
        content.child(
            div()
                .id("history-review-files")
                .role(Role::ListBox)
                .aria_label(ui::t("File operations"))
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(paths)
                .vertical_scrollbar_for(&self.review_scroll, window, cx),
        )
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let body = v_flex().w_full().flex_1().min_h_0().gap_2().px_3().pb_2();
        if let State::Confirm(action) = self.state {
            return body.child(self.confirmation(action, window, cx));
        }
        if self.working() {
            let status = match self.state {
                State::Working(Action::Clear) => ui::t("Clearing worktree history…"),
                State::OpeningEditors => ui::t("Restoring files to editors…"),
                _ => ui::t("Saving restored files…"),
            };
            return body.child(
                h_flex()
                    .id("history-working")
                    .role(Role::Status)
                    .aria_label(status)
                    .size_full()
                    .gap_2()
                    .justify_center()
                    .child(ui::SpinnerLabel::new())
                    .child(small(status)),
            );
        }
        let mut body = body.child(self.toolbar(window, cx));
        if matches!(self.state, State::Listing | State::Reading) && self.entries.is_empty() {
            return body.child(self.panes(window, cx));
        }
        if self.unreadable != 0 {
            let warning = format!(
                "{} ({})",
                ui::t("Unreadable records are included in Clear History"),
                self.unreadable
            );
            body = body.child(small(warning).color(Color::Warning));
        }
        if self.entries.is_empty() {
            let (icon, text, color, role) = match self.state {
                State::Error(error) => (IconName::Warning, error, Color::Warning, Role::Alert),
                _ if !self.filter.read(cx).is_empty(cx) => (
                    IconName::MagnifyingGlass,
                    ui::t("No matching history. Try another path or text."),
                    Color::Muted,
                    Role::Status,
                ),
                _ => (
                    IconName::Clock,
                    ui::t("No local history is available for this location."),
                    Color::Muted,
                    Role::Status,
                ),
            };
            return body.child(
                message(icon, text, color)
                    .id("history-list-status")
                    .role(role)
                    .aria_label(text),
            );
        }
        if let Some(receipt) = &self.receipt {
            let status = if receipt.undone {
                ui::t("Restore undone and saved to disk.")
            } else {
                ui::t("Restored and saved to disk.")
            };
            body = body.child(
                h_flex()
                    .id("history-receipt")
                    .debug_selector(|| "history-receipt".into())
                    .role(Role::Status)
                    .aria_label(status)
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .flex_none()
                    .child(
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Success),
                    )
                    .child(small(status).flex_1())
                    .child(
                        Button::new("history-back", ui::t("Back to history"))
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .on_click(cx.listener(|dialog, _, window, cx| {
                                dialog.focus.focus(window, cx);
                                dialog.refresh(cx);
                            })),
                    ),
            );
        }
        body = body.child(self.panes(window, cx));
        let status = match self.state {
            State::Error(error) => Some((error, Color::Error)),
            State::Ready if self.selection.available() < self.selection.rows.len() => Some((
                if self.source() == Some(HistorySource::Java) {
                    ui::t("A file has changed. The Java operation cannot be restored.")
                } else if self.selection.whole {
                    ui::t("A file has changed. Resolve the conflict and refresh local history.")
                } else {
                    ui::t("Changed files are excluded from restore.")
                },
                Color::Warning,
            )),
            State::Ready if self.identical_file_operation() => Some((
                ui::t("The file already matches this version."),
                Color::Muted,
            )),
            State::Ready if self.source() == Some(HistorySource::Java) => Some((
                ui::t("Java refactorings are restored and saved as a group."),
                Color::Muted,
            )),
            State::Ready if self.undoing() => Some((
                ui::t("Preview of changes that will undo this restore."),
                Color::Muted,
            )),
            State::Ready if self.selection.whole => Some((
                if self.selection.rows.len() > 1 {
                    ui::t("All listed files will be restored together and saved to disk.")
                } else {
                    ui::t("Restoring this version will change the file on disk.")
                },
                Color::Muted,
            )),
            State::Ready => Some((
                ui::t("Restored files stay unsaved until you save them."),
                Color::Muted,
            )),
            _ => None,
        };
        body.when_some(status, |body, (text, color)| {
            body.child(
                div()
                    .id("history-status")
                    .role(if matches!(color, Color::Error | Color::Warning) {
                        Role::Alert
                    } else {
                        Role::Status
                    })
                    .aria_label(text)
                    .flex_none()
                    .child(small(text).color(color)),
            )
        })
    }

    fn footer(&self, cx: &Context<Self>) -> ModalFooter {
        let confirming = matches!(self.state, State::Confirm(_));
        let mut actions = h_flex().debug_selector(|| "history-actions".into()).gap_2();
        if self.working() {
            return ModalFooter::new().end_slot(
                actions.child(Button::new("history-working-cancel", ui::t("Close")).disabled(true)),
            );
        }
        actions = actions.child(
            Button::new(
                "history-cancel",
                if confirming {
                    ui::t("Cancel")
                } else {
                    ui::t("Close")
                },
            )
            .tab_index(0_isize)
            .when(
                !self.can_filter() || self.filter.read(cx).is_empty(cx),
                |button| {
                    button.key_binding(KeyBinding::for_action_in(&menu::Cancel, &self.focus, cx))
                },
            )
            .on_click(cx.listener(|dialog, _, window, cx| dialog.dismiss(window, cx))),
        );
        if let State::Confirm(action) = self.state {
            let label = match action {
                Action::Clear => ui::t("Clear worktree history"),
                Action::Restore if self.undoing() => ui::t("Undo and save"),
                Action::Restore if self.selection.whole => ui::t("Restore and save"),
                Action::Restore => ui::t("Restore"),
            };
            actions = actions.child(
                Button::new("history-confirm", label)
                    .tab_index(0_isize)
                    .style(ButtonStyle::Tinted(
                        if action == Action::Clear || self.deleting() {
                            TintColor::Error
                        } else {
                            TintColor::Accent
                        },
                    ))
                    .key_binding(KeyBinding::for_action_in(
                        &menu::SecondaryConfirm,
                        &self.focus,
                        cx,
                    ))
                    .on_click(cx.listener(|dialog, click: &gpui::ClickEvent, window, cx| {
                        if click.click_count() <= 1 {
                            dialog.apply(window, cx);
                        }
                    })),
            );
        } else if self.state == State::Ready {
            let action = if self.undoing() {
                ui::t("Undo restore")
            } else {
                ui::t("Restore")
            };
            let label = if self.selection.rows.len() > 1 {
                format!("{action}  ({})", self.selection.checked.len())
            } else {
                action.to_owned()
            };
            actions = actions.child(
                Button::new("history-restore", label)
                    .tab_index(0_isize)
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .disabled(!self.allowed(Action::Restore))
                    .on_click(cx.listener(|dialog, _, window, cx| {
                        dialog.review(Action::Restore, window, cx)
                    })),
            );
        }
        ModalFooter::new().end_slot(actions)
    }

    fn dialog_size(&self, window: &Window) -> gpui::Size<Pixels> {
        let viewport = window.viewport_size();
        let width = dialog_width(window);
        let rem = window.rem_size();
        let available = (viewport.height - rems(8.).to_pixels(rem)).max(px(0.));
        let height = (viewport.height * 0.76).min(available);
        let review_width = width.min(rems(35.).to_pixels(rem));
        let requested = match self.state {
            State::Confirm(Action::Clear) => 11.,
            State::Confirm(Action::Restore) => {
                let rows = self.selection.checked.len().min(10) as f32;
                9.75 + rows * 1.75 + if self.deleting() { 1.75 } else { 0. }
            }
            State::Working(_) | State::OpeningEditors => 11.,
            _ => return gpui::size(width, px(665.).min(height)),
        };
        gpui::size(review_width, rems(requested).to_pixels(rem).min(height))
    }
}

impl Render for LocalHistory {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self
            .root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.to_string_lossy().into_owned());
        let tree_only = self.origin.path.is_empty()
            || matches!(
                self.state,
                State::Confirm(Action::Clear) | State::Working(Action::Clear)
            );
        let scope = if tree_only {
            format!("{} · {root}", ui::t("Worktree"))
        } else {
            let path = self.origin.path.as_unix_str();
            let suffix = if self.directory { "/" } else { "" };
            format!("{root}/{path}{suffix}")
        };
        let size = self.dialog_size(window);
        let scope_width = (size.width - rems(11.).to_pixels(window.rem_size())).max(px(0.));
        let header = ModalHeader::new()
            .icon(Icon::new(IconName::HistoryRerun).color(Color::Muted))
            .headline(ui::t("Local History"))
            .child(
                div()
                    .id("history-scope")
                    .role(Role::Label)
                    .aria_label(scope.clone())
                    .tooltip(Tooltip::text(scope.clone()))
                    .max_w(scope_width)
                    .min_w_0()
                    .child(small(scope).truncate_middle().color(Color::Muted)),
            );
        v_flex()
            .id("local-history")
            .debug_selector(|| "local-history-dialog".into())
            .role(Role::Dialog)
            .aria_label(ui::t("Local History"))
            .key_context("LocalHistory")
            .track_focus(&self.focus)
            .w(size.width)
            .h(size.height)
            .overflow_hidden()
            .elevation_3(cx)
            .on_action(
                cx.listener(|dialog, _: &menu::Cancel, window, cx| dialog.cancel(window, cx)),
            )
            .on_action(
                cx.listener(|dialog, _: &menu::Confirm, window, cx| dialog.confirm(window, cx)),
            )
            .on_action(
                cx.listener(|dialog, _: &menu::SecondaryConfirm, window, cx| {
                    dialog.apply(window, cx)
                }),
            )
            .on_key_down(cx.listener(Self::key_down))
            .child(
                Modal::new("local-history-modal", None)
                    .header(header)
                    .child(self.body(window, cx))
                    .footer(self.footer(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use ui::ScrollableHandle as _;

    #[gpui::test]
    fn local_history_shortcut_respects_workspace_context_and_user_bindings(
        cx: &mut TestAppContext,
    ) {
        crate::editor_tests::init_test(cx, |_| {});
        cx.update(|cx| {
            for platform in ["macos", "linux", "windows"] {
                let path = format!("keymaps/default-{platform}.json");
                let keys = settings::KeymapFile::load_asset_allow_partial_failure(&path, cx)
                    .expect("default bindings");
                let mut keymap = gpui::Keymap::new(keys);
                let matches = |map: &gpui::Keymap, key: &str, context: &str| {
                    let stack = [
                        gpui::KeyContext::parse("Workspace").expect("workspace"),
                        gpui::KeyContext::parse(context).expect("focused view"),
                    ];
                    let input = [
                        gpui::Keystroke::parse_with_os(key, cx.platform_info().os).expect("key")
                    ];
                    let (bindings, pending) = map.bindings_for_input(&input, &stack);
                    assert!(!pending, "{platform}: {key} is a chord prefix");
                    bindings
                        .first()
                        .map(|binding| binding.action().name().to_owned())
                };
                for context in [
                    "Editor mode=full",
                    "ProjectPanel menu not_editing",
                    "OutlinePanel not_editing",
                    "GitPanel ChangesList",
                ] {
                    assert_eq!(
                        matches(&keymap, "alt-shift-c", context).as_deref(),
                        Some("workspace::RecentChanges"),
                        "{platform} {context}"
                    );
                    if platform == "windows" && !context.starts_with("Editor") {
                        assert_eq!(
                            matches(&keymap, "ctrl-shift-c", context).as_deref(),
                            Some("workspace::CopyPath"),
                            "{context}"
                        );
                    }
                }
                for context in [
                    "Terminal",
                    "AgentPanel",
                    "Editor mode=single_line",
                    "LocalHistory",
                    "Picker",
                ] {
                    assert_ne!(
                        matches(&keymap, "alt-shift-c", context).as_deref(),
                        Some("workspace::RecentChanges"),
                        "{platform} {context}"
                    );
                }
                keymap.add_bindings([gpui::KeyBinding::new(
                    "alt-shift-c",
                    menu::Cancel,
                    Some("Workspace"),
                )]);
                assert_eq!(
                    matches(&keymap, "alt-shift-c", "Editor mode=full").as_deref(),
                    Some("menu::Cancel")
                );
            }
        });
    }

    #[gpui::test]
    async fn local_history_filter_owns_typing_and_cancels_an_older_query(cx: &mut TestAppContext) {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            let keys = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("platform bindings");
            cx.bind_keys(keys);
        });
        cx.dispatch_action(RecentChanges);
        cx.run_until_parked();
        let dialog = cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("history")
        });
        let find = if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        };
        cx.simulate_keystrokes(find);
        cx.simulate_input("older");
        let revision = cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert!(view.filter.focus_handle(cx).is_focused(window));
            assert_eq!(view.filter.read(cx).text(cx), "older");
            assert_eq!(view.state, State::Listing);
            assert!(!view.allowed(Action::Clear) && !view.allowed(Action::Restore));
            view.revision
        });
        cx.simulate_keystrokes(find);
        cx.simulate_input("replace");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert!(view.focus.is_focused(window));
            assert_eq!(view.filter.read(cx).text(cx), "replace");
            assert!(view.revision > revision);
        });
        cx.simulate_keystrokes("escape");
        cx.executor().advance_clock(Duration::from_millis(180));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert!(view.filter.read(cx).is_empty(cx));
            assert_eq!(view.state, State::Error(restricted()));
            assert!(view.focus.is_focused(window));
            assert!(view.request.is_none() && view.entries.is_empty());
        });
        cx.simulate_keystrokes(find);
        cx.simulate_keystrokes("r escape");
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert!(view.filter.read(cx).is_empty(cx));
            assert!(view.focus.is_focused(window));
        });
        cx.simulate_keystrokes("escape");
        cx.update(|_, cx| {
            assert!(
                workspace
                    .read(cx)
                    .active_modal::<LocalHistory>(cx)
                    .is_none()
            )
        });
    }

    #[test]
    fn local_history_disk_no_op_keeps_moves_and_empty_file_operations_available() {
        let root = Path::new(util::path!("/project"));
        let mut edit = change(root, "current.txt");
        edit.before = edit.after.clone();
        let identical = |changes: &[HistoryChange]| {
            Selection::new(root, changes, &[], true, 0)
                .expect("operation")
                .identical
        };
        assert!(identical(std::slice::from_ref(&edit)));
        let mut moved = edit.clone();
        moved.old_path = Some(root.join("before.txt"));
        assert!(!identical(&[edit, moved.clone()]));
        moved.before.clear();
        moved.after.clear();
        moved.old_path = None;
        assert!(!identical(std::slice::from_ref(&moved)));
        moved.old_path = moved.new_path.take();
        assert!(!identical(&[moved]));
    }

    #[test]
    fn local_history_restore_reports_only_known_reasons() {
        for (reason, label) in [
            (
                "The Git branch or commit changed. Request another preview.",
                ui::t("The Git branch or commit changed. Request another preview."),
            ),
            (
                "Cannot verify the Git checkout. Request another preview.",
                ui::t("Cannot verify the Git checkout. Request another preview."),
            ),
            ("Local history changed. Open the preview again", stale()),
            (
                "Local history requires a trusted, local, unshared worktree",
                restricted(),
            ),
        ] {
            assert_eq!(restore_error(anyhow::anyhow!(reason)), label);
            let unexpected = anyhow::anyhow!("{reason}: internal details");
            assert_eq!(
                restore_error(unexpected),
                ui::t(
                    "Could not restore these files. Refresh local history to check for conflicts."
                )
            );
        }
    }

    #[gpui::test]
    async fn local_history_ambiguous_worktrees_require_a_choice(cx: &mut TestAppContext) {
        crate::editor_tests::init_test(cx, |_| {});
        let fs = project::FakeFs::new(cx.executor());
        let first = Path::new(util::path!("/first"));
        let second = Path::new(util::path!("/second"));
        for root in [first, second] {
            fs.insert_tree(root, serde_json::json!({ "readme.txt": "contents" }))
                .await;
        }
        let project = Project::test(fs, [first, second], cx).await;
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        for choice in [ui::t("Cancel"), second.to_str().expect("test path")] {
            workspace.update_in(cx, |workspace, window, cx| {
                recent_changes(workspace, &RecentChanges, window, cx);
            });
            cx.run_until_parked();
            assert!(cx.has_pending_prompt());
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_modal::<LocalHistory>(cx).is_none());
            });
            cx.simulate_prompt_answer(choice);
            cx.run_until_parked();
        }
        workspace.read_with(cx, |workspace, cx| {
            let dialog = workspace
                .active_modal::<LocalHistory>(cx)
                .expect("chosen tree");
            let view = dialog.read(cx);
            assert_eq!(view.root.as_ref(), second);
            assert!(view.origin.path.is_empty());
            assert!(view.editor.is_none());
        });
    }

    #[gpui::test]
    async fn local_history_editor_transaction_has_a_destination_without_a_source_editor(
        cx: &mut TestAppContext,
    ) {
        crate::editor_tests::init_test(cx, |_| {});
        let project = Project::test(project::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let source = cx.new(|cx| language::Buffer::local("current", cx));
        let edit = source.update(cx, |buffer, cx| {
            buffer.set_text("restored", cx);
            buffer.finalize_last_transaction().cloned().expect("edit")
        });
        let transaction =
            project::ProjectTransaction([(source.clone(), edit)].into_iter().collect());
        let mut context = cx.update(|window, cx| window.to_async(cx));
        Editor::open_transaction_in_workspace(
            None,
            workspace.downgrade(),
            transaction,
            ui::t("Local History").to_owned(),
            &mut context,
        )
        .await
        .expect("open transaction");
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let destination = workspace.active_item_as::<Editor>(cx).expect("destination");
            let buffers = destination.read(cx).buffer().read(cx);
            assert!(buffers.all_buffers().contains(&source));
            assert!(source.read(cx).is_dirty());
        });
    }

    #[gpui::test]
    async fn local_history_recent_changes_uses_the_root_without_broadening_editor_history(
        cx: &mut TestAppContext,
    ) {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        let editor = cx.editor.clone();
        let file = cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_project_path(cx)
                .expect("active path")
        });
        cx.dispatch_action(crate::actions::ShowLocalHistory);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let dialog = workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("file history");
            let view = dialog.read(cx);
            assert_eq!(view.origin, file);
            assert!(view.focus.is_focused(window));
            assert!(!view.show_files());
            assert_eq!(view.next_pane(false), Pane::Diff);
        });
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        cx.dispatch_action(RecentChanges);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let dialog = workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("recent changes");
            let view = dialog.read(cx);
            assert!(view.origin.path.is_empty());
            assert_eq!(view.tree, file.worktree_id);
            assert!(view.show_files());
            assert!(view.host_active(cx));
            assert!(view.focus.is_focused(window));
        });
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
    }

    fn change(root: &Path, path: &str) -> HistoryChange {
        let path = root.join(path);
        HistoryChange {
            old_path: Some(path.clone()),
            new_path: Some(path),
            before: "original\n".into(),
            after: "current\n".into(),
        }
    }

    #[test]
    fn local_history_conflicts_block_whole_operations_and_are_never_checked_for_buffer_edits() {
        let root = Path::new(util::path!("/project"));
        let edits = [
            change(root, "first"),
            change(root, "second"),
            change(root, "third"),
        ];
        let mut selection = Selection::new(root, &edits, &[1], false, 0).expect("buffer edits");
        assert_eq!(selection.checked, BTreeSet::from([0]));
        selection.toggle(1);
        assert_eq!(selection.checked, BTreeSet::from([0]));
        selection.toggle_all();
        assert_eq!(selection.checked, BTreeSet::from([0, 2]));
        assert!(selection.can_restore());
        selection.toggle_all();
        assert!(!selection.can_restore());
        let mut java = Selection::new(root, &edits, &[2], true, 0).expect("Java edits");
        java.toggle(2);
        java.toggle_all();
        assert_eq!(java.checked.len(), 3);
        assert!(!java.can_restore());
        assert!(
            Selection::new(root, &edits, &[], true, 2)
                .expect("all files")
                .can_restore()
        );
        assert!(Selection::new(root, &edits, &[3], false, 0).is_none());
    }

    #[test]
    fn local_history_restore_moves_are_reversed_and_paths_cannot_escape_the_tree() {
        let root = Path::new(util::path!("/project"));
        let mut file = change(root, "Old.java");
        file.new_path = Some(root.join("New.java"));
        let row = FileRow::new(root, &file, false).expect("move");
        assert_eq!(row.path, "New.java → Old.java");
        assert_eq!(row.kind, RestoreKind::Move);
        file.new_path = None;
        assert_eq!(
            FileRow::new(root, &file, false).expect("recreate").kind,
            RestoreKind::Create
        );
        file.new_path = file.old_path.take();
        assert_eq!(
            FileRow::new(root, &file, false).expect("delete").kind,
            RestoreKind::Remove
        );
        file.new_path = Some(root.join("../Other.java"));
        assert!(FileRow::new(root, &file, false).is_none());
        file.new_path = Some(Path::new(util::path!("/another")).join("Other.java"));
        assert!(FileRow::new(root, &file, false).is_none());
    }

    #[test]
    fn local_history_diff_runs_from_current_content_to_original_content() {
        let root = Path::new(util::path!("/project"));
        let mut file = change(root, "File.java");
        let diff = Diff::build(file.clone());
        assert!(diff.text.contains("-current"));
        assert!(diff.text.contains("+original"));
        file.before = "修复\n".repeat(800);
        let diff = Diff::build(file);
        let mut recovered = String::new();
        for range in diff.blocks {
            recovered.push_str(diff.text.get(range).expect("valid UTF-8 chunk"));
        }
        assert_eq!(recovered, diff.text);
        assert_eq!(timestamp(u64::MAX), ui::t("Unknown"));
        assert_ne!(timestamp(1_700_000_000_001), timestamp(1_700_000_000_002));
    }

    #[gpui::test]
    async fn local_history_restricted_store_cannot_restore_and_cancel_returns_focus(
        cx: &mut TestAppContext,
    ) {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        let editor = cx.editor.clone();
        cx.update(|window, cx| editor.update(cx, |editor, cx| show(editor, window, cx)));
        cx.run_until_parked();
        let dialog = cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("local history dialog")
        });
        cx.dispatch_action(menu::SecondaryConfirm);
        cx.update(|_, cx| {
            let view = dialog.read(cx);
            assert_eq!(view.state, State::Error(restricted()));
            assert!(!view.allowed(Action::Restore) && !view.allowed(Action::Clear));
            assert!(view.entries.is_empty() && view.diff.text.is_empty());
        });
        cx.dispatch_action(menu::Cancel);
        cx.update(|window, cx| {
            assert!(
                workspace
                    .read(cx)
                    .active_modal::<LocalHistory>(cx)
                    .is_none()
            );
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn local_history_long_review_keeps_every_path_and_the_actions_in_a_short_window(
        cx: &mut TestAppContext,
    ) {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        cx.simulate_resize(gpui::size(px(465.), px(450.)));
        cx.dispatch_action(RecentChanges);
        cx.run_until_parked();
        let dialog = cx.update(|_, cx| {
            let dialog = workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("history");
            dialog.update(cx, |view, cx| {
                let changes = (0..18)
                    .map(|index| {
                        let mut file = change(&view.root, &format!("archive/file-{index}.txt"));
                        file.old_path = None;
                        file.before.clear();
                        file
                    })
                    .collect::<Vec<_>>();
                view.selection = Selection::new(&view.root, &changes, &[], true, 0).expect("files");
                view.state = State::Confirm(Action::Restore);
                assert!(view.deleting());
                assert!(!view.allowed(Action::Restore));
                cx.notify();
            });
            dialog
        });
        cx.run_until_parked();
        cx.simulate_accessibility_activation();
        cx.simulate_keystrokes("end");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            let bounds = view.review_scroll.viewport();
            assert!(bounds.left() >= px(0.) && bounds.right() <= px(465.));
            assert!(bounds.size.height > px(0.) && bounds.bottom() < px(450.));
            assert!(view.review_scroll.is_scrollable());
            assert_eq!(view.review_cursor, 17);
            assert!(view.focus.is_focused(window));
            let surface = window.debug_a11y_tree_json().expect("review accessibility");
            let (title, detail) = view.confirmation_text(Action::Restore);
            assert!(surface.contains(title) && surface.contains(detail));
            assert!(surface.contains("file-17.txt"));
        });
        #[cfg(debug_assertions)]
        {
            let title = cx
                .debug_bounds("history-confirmation-title")
                .expect("title");
            let actions = cx.debug_bounds("history-actions").expect("footer");
            let rows = cx.update(|_, cx| dialog.read(cx).review_scroll.viewport());
            assert!(title.bottom() <= rows.top() && rows.bottom() <= actions.top());
            assert!(actions.right() <= px(465.) && actions.bottom() <= px(450.));
        }
    }

    #[gpui::test]
    async fn local_history_visible_files_and_confirmation_disappear_on_history_changes(
        cx: &mut TestAppContext,
    ) {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        let editor = cx.editor.clone();
        cx.simulate_resize(gpui::size(px(1250.), px(780.)));
        cx.update(|window, cx| editor.update(cx, |editor, cx| show(editor, window, cx)));
        cx.run_until_parked();
        let dialog = cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_modal::<LocalHistory>(cx)
                .expect("local history dialog")
        });
        // FakeFs has no durable history. Exercise the rendered selection model
        // without fabricating a project-issued restore capability.
        let (tree, project) = cx.update(|_, cx| {
            dialog.update(cx, |view, cx| {
                let changes = [
                    change(&view.root, "One.java"),
                    change(&view.root, "Two.java"),
                ];
                view.entries = vec![HistoryEntry {
                    id: "test-record".into(),
                    source: HistorySource::Replace,
                    timestamp: 1_700_000_000_000,
                    file_count: 2,
                    saved: false,
                    primary_path: "archive/One.java".into(),
                }];
                view.selection =
                    Selection::new(&view.root, &changes, &[1], false, 0).expect("selection");
                view.diff = Diff::build(changes.first().expect("first").clone());
                view.diff_rows.reset(view.diff.blocks.len());
                view.state = State::Ready;
                view.pane = Pane::Files;
                cx.notify();
                (view.tree, view.project.clone())
            })
        });
        cx.run_until_parked();
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert!(view.show_files());
            let record = view.history_scroll.viewport();
            let file = view.file_scroll.viewport();
            let diff = view.diff_rows.viewport_bounds();
            assert!(
                record.size.width > px(0.) && file.size.width > px(0.) && diff.size.width > px(0.)
            );
            assert!(record.right() <= file.left() && file.right() <= diff.left());
            let surface = window
                .debug_a11y_tree_json()
                .expect("history accessibility");
            assert!(surface.contains("Dialog") && surface.contains("One.java"));
            assert!(surface.contains("archive/One.java"));
        });
        #[cfg(debug_assertions)]
        {
            let record = cx.debug_bounds("history-record-0").expect("record");
            let file = cx.debug_bounds("history-file-0").expect("file");
            let diff = cx.debug_bounds("history-diff").expect("diff");
            assert!(record.right() <= file.left() && file.right() <= diff.left());
        }
        cx.simulate_keystrokes("space");
        cx.update(|_, cx| {
            assert!(dialog.read(cx).selection.checked.is_empty());
            assert!(!dialog.read(cx).allowed(Action::Restore));
        });
        cx.simulate_resize(gpui::size(px(465.), px(700.)));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            let bounds = view.file_scroll.viewport();
            assert!(
                bounds.left() >= px(0.) && bounds.right() <= px(465.) && bounds.size.width > px(0.)
            );
            let surface = window
                .debug_a11y_tree_json()
                .expect("file list accessibility");
            assert!(surface.contains("One.java"));
            assert!(!surface.contains(&timestamp(1_700_000_000_000)));
        });
        #[cfg(debug_assertions)]
        {
            let bounds = cx.debug_bounds("local-history-dialog").expect("dialog");
            assert!(bounds.left() >= px(0.) && bounds.right() <= px(465.));
            assert!(cx.debug_bounds("history-file-0").is_some());
            assert!(cx.debug_bounds("history-record-0").is_none());
        }
        cx.simulate_resize(gpui::size(px(465.), px(450.)));
        cx.simulate_keystrokes("left delete");
        #[cfg(debug_assertions)]
        assert!(cx.debug_bounds("history-confirmation").is_some());
        cx.dispatch_action(menu::Confirm);
        cx.update(|window, cx| {
            let view = dialog.read(cx);
            assert_eq!(view.state, State::Confirm(Action::Clear));
            let size = view.dialog_size(window);
            assert!(size.width <= px(465.) && size.height < px(260.));
            let surface = window
                .debug_a11y_tree_json()
                .expect("worktree confirmation");
            let (title, detail) = view.confirmation_text(Action::Clear);
            assert!(surface.contains(title) && surface.contains(detail));
        });
        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        cx.update(|_, cx| project.update(cx, |_, cx| cx.emit(Event::LocalHistoryChanged(tree))));
        cx.run_until_parked();
        cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = dialog.read(cx);
            assert_eq!(view.state, State::Error(stale()));
            assert!(
                view.entries.is_empty()
                    && view.diff.text.is_empty()
                    && view.selection.rows.is_empty()
            );
            assert!(!view.allowed(Action::Clear));
        });
        #[cfg(debug_assertions)]
        assert!(cx.debug_bounds("history-confirmation").is_none());
        cx.update(|_, cx| {
            dialog.update(cx, |view, cx| {
                for state in [State::OpeningEditors, State::Working(Action::Restore)] {
                    view.state = state;
                    view.request = Some(Task::ready(()));
                    view.leave_host(cx);
                    assert!(view.request.is_none());
                    assert_eq!(view.state, State::Error(restricted()));
                }
            });
        });
    }
}
