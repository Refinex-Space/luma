use crate::Editor;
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
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Toast, Workspace, notifications::NotificationId};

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
            let project = workspace.project().clone();
            let root = path
                .as_ref()
                .and_then(|path| project.read(cx).worktree_for_id(path.worktree_id, cx))
                .map(|tree| tree.read(cx).abs_path());
            let (Some(path), Some(root)) = (path, root) else {
                workspace.show_toast(
                    Toast::new(NotificationId::unique::<LocalHistory>(), restricted()),
                    cx,
                );
                return;
            };
            let owner = cx.weak_entity();
            workspace.toggle_modal(window, cx, |_, cx| {
                let mut dialog = LocalHistory::new(project, owner, editor, path, root, cx);
                dialog.refresh(cx);
                dialog
            });
        });
    });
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

fn source_label(source: HistorySource) -> &'static str {
    match source {
        HistorySource::Java => ui::t("Java Refactoring"),
        HistorySource::Replace => ui::t("Replace in Files"),
        HistorySource::Agent => ui::t("Agent"),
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
        .format("%Y-%m-%d %H:%M:%S")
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
    Error(&'static str),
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
    editor: WeakEntity<Editor>,
    tree: WorktreeId,
    root: Arc<Path>,
    origin: ProjectPath,
    focus: FocusHandle,
    pane: Pane,
    state: State,
    entries: Vec<HistoryEntry>,
    unreadable: usize,
    entry: usize,
    operation: Option<HistoryOperation>,
    selection: Selection,
    file: usize,
    diff: Diff,
    history_scroll: UniformListScrollHandle,
    file_scroll: UniformListScrollHandle,
    diff_rows: ListState,
    request: Option<Task<()>>,
    revision: u64,
}

impl LocalHistory {
    fn new(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        editor: WeakEntity<Editor>,
        origin: ProjectPath,
        root: Arc<Path>,
        cx: &mut Context<Self>,
    ) -> Self {
        let tree = origin.worktree_id;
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
                    dialog.invalidate(restricted(), cx);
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
                dialog.invalidate(stale(), cx);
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
            focus: cx.focus_handle(),
            pane: Pane::History,
            state: State::Listing,
            entries: Vec::new(),
            unreadable: 0,
            entry: 0,
            operation: None,
            selection: Selection::default(),
            file: 0,
            diff: Diff::default(),
            history_scroll: UniformListScrollHandle::new(),
            file_scroll: UniformListScrollHandle::new(),
            diff_rows: ListState::new(0, ListAlignment::Top, px(90.)),
            request: None,
            revision: 0,
        }
    }

    fn host_active(&self, cx: &App) -> bool {
        let (Some(workspace), Some(editor)) = (self.workspace.upgrade(), self.editor.upgrade())
        else {
            return false;
        };
        let project = self.project.read(cx);
        let owner = workspace.read(cx);
        owner.project() == &self.project
            && project.is_local()
            && !project.is_shared()
            && !project.is_read_only(cx)
            && owner.multi_workspace().is_none_or(|multi| {
                multi
                    .upgrade()
                    .is_some_and(|multi| multi.read(cx).workspace() == &workspace)
            })
            && editor.read(cx).workspace().as_ref() == Some(&workspace)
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
        matches!(self.state, State::Working(_))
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
        self.entries.clear();
        self.unreadable = 0;
        self.state = State::Error(reason);
        self.pane = Pane::History;
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        self.reset_preview();
        self.entries.clear();
        self.unreadable = 0;
        self.history_scroll = UniformListScrollHandle::new();
        self.pane = Pane::History;
        self.state = State::Listing;
        let revision = self.revision;
        let request = self.project.update(cx, |project, cx| {
            project.local_history_listing(self.tree, cx)
        });
        self.request = Some(cx.spawn(async move |dialog, cx| {
            let result = request.await;
            dialog
                .update(cx, |dialog, cx| {
                    if dialog.revision != revision {
                        return;
                    }
                    dialog.request = None;
                    match result {
                        Ok(listing) => {
                            dialog.unreadable = listing.unreadable;
                            dialog.entries = listing.entries;
                            if dialog.entries.is_empty() {
                                dialog.state = State::Empty;
                            } else {
                                dialog.read_entry(0, cx);
                            }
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
        let Some(entry) = self.entries.get(index).cloned() else {
            return;
        };
        self.reset_preview();
        self.state = State::Reading;
        self.entry = index;
        self.history_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        let revision = self.revision;
        let task = self.project.update(cx, |project, cx| {
            project.read_local_history(self.tree, entry.id.clone(), cx)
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
                        dialog.state =
                            State::Error(ui::t("Could not preview this local history record"));
                        dialog.pane = Pane::History;
                        cx.notify();
                        return;
                    };
                    if operation.tree != dialog.tree
                        || operation.entry != entry
                        || operation.changes.len() != entry.file_count
                        || entry.saved != (entry.source == HistorySource::Java)
                    {
                        dialog.invalidate(stale(), cx);
                        return;
                    }
                    let origin = dialog.root.join(dialog.origin.path.as_std_path());
                    let cursor = operation
                        .changes
                        .iter()
                        .position(|change| {
                            change.new_path.as_ref() == Some(&origin)
                                || change.old_path.as_ref() == Some(&origin)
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
                Action::Restore => self.operation.is_some() && self.selection.can_restore(),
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
        let request = match action {
            Action::Clear => {
                let clear = self
                    .project
                    .update(cx, |project, cx| project.clear_local_history(self.tree, cx));
                cx.spawn(async move |_, _| {
                    clear.await.map(|_| project::ProjectTransaction::default())
                })
            }
            Action::Restore => {
                let Some(operation) = self.operation.take() else {
                    return;
                };
                let selected = self.selection.checked.iter().copied().collect();
                self.project.update(cx, |project, cx| {
                    project.restore_local_history(operation, selected, cx)
                })
            }
        };
        self.reset_preview();
        self.entries.clear();
        self.unreadable = 0;
        self.state = State::Working(action);
        let workspace = self.workspace.clone();
        let editor = self.editor.clone();
        // The modal owns the preflight. Destroying its host must cancel a
        // pending restore rather than leave unattached dirty buffers.
        self.request = Some(cx.spawn_in(window, async move |dialog, cx| {
            let outcome = match request.await {
                Ok(transaction) if transaction.0.is_empty() => Ok(()),
                Ok(transaction) => {
                    Editor::open_project_transaction(&editor, workspace, transaction, ui::t("Local History").to_owned(), cx)
                        .await.map_err(|_| ui::t("Could not open the restored files"))
                }
                Err(_) => Err(match action {
                    Action::Clear => ui::t("Could not clear local history"),
                    Action::Restore => ui::t("Could not restore these files. Refresh local history to check for conflicts."),
                }),
            };
            dialog.update(cx, |dialog, cx| {
                dialog.request = None;
                dialog.state = State::Empty;
                match outcome {
                    Ok(()) if action == Action::Restore => cx.emit(DismissEvent),
                    Ok(()) => {
                        dialog.pane = Pane::History;
                        cx.notify();
                    }
                    Err(message) => dialog.invalidate(message, cx),
                }
            }).log_err();
        }));
        cx.notify();
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        if let State::Confirm(_) = self.state {
            self.state = if self.operation.is_some() {
                State::Ready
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
            self.pane = pane;
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state != State::Ready {
            return;
        }
        match self.pane {
            Pane::History => self.set_pane(Pane::Files, window, cx),
            Pane::Files => self.set_pane(Pane::Diff, window, cx),
            Pane::Diff => self.review(Action::Restore, window, cx),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if self.working() || modifiers.alt || !self.focus.is_focused(window) {
            return;
        }
        if key == "escape" {
            self.dismiss(window, cx);
        } else if modifiers.control || modifiers.platform {
            match key {
                "a" if self.pane == Pane::Files && self.state == State::Ready => {
                    self.selection.toggle_all()
                }
                "enter" => self.apply(window, cx),
                _ => return,
            }
        } else if matches!(self.state, State::Confirm(_)) {
            return;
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
                    let pane = match (self.pane, back) {
                        (Pane::History, true) | (Pane::Files, false) => Pane::Diff,
                        (Pane::Files, true) | (Pane::Diff, false) => Pane::History,
                        _ => Pane::Files,
                    };
                    self.set_pane(pane, window, cx);
                }
                "space" if self.pane == Pane::Files => self.selection.toggle(self.file),
                "up" | "down" | "home" | "end" | "pageup" | "pagedown" => {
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
                    match self.pane {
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
                            let page = (self.diff_rows.viewport_bounds().size.height - px(24.))
                                .max(px(24.));
                            match key {
                                "up" => self.diff_rows.scroll_by(px(-22.)),
                                "down" => self.diff_rows.scroll_by(px(22.)),
                                "home" => self.diff_rows.scroll_to(Default::default()),
                                "end" => self.diff_rows.scroll_to_end(),
                                "pageup" => self.diff_rows.scroll_by(-page),
                                _ => self.diff_rows.scroll_by(page),
                            }
                        }
                    }
                }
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

fn compact(window: &Window) -> bool {
    dialog_width(window) < rems(56.).to_pixels(window.rem_size())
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
            "{title} · {date} · {saved} · {} {}",
            ui::t("Files"),
            entry.file_count
        );
        let icon = match entry.source {
            HistorySource::Java => IconName::Code,
            HistorySource::Replace => IconName::Replace,
            HistorySource::Agent => IconName::AgentTask,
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
                        .child(small(title).weight(FontWeight::MEDIUM).truncate().flex_1())
                        .child(
                            small(entry.file_count.to_string())
                                .color(Color::Muted)
                                .flex_none(),
                        ),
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
                        if compact(window) {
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
        let (folder, name) = file
            .path
            .rsplit_once(['/', '\\'])
            .unwrap_or(("", &file.path));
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
                .on_click(cx.listener(move |dialog, _, window, cx| {
                    if dialog.state != State::Ready || dialog.revision != revision {
                        return;
                    }
                    if dialog.file != index {
                        dialog.preview_file(index, cx);
                    }
                    dialog.set_pane(
                        if compact(window) {
                            Pane::Diff
                        } else {
                            Pane::Files
                        },
                        window,
                        cx,
                    );
                }))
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
                let title = if file.is_some_and(|file| file.conflict) {
                    ui::t("The file changed after this operation")
                } else {
                    ui::t("Current → Restored")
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
        let compact = compact(window);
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
            if compact && pane != self.pane {
                continue;
            }
            let section = v_flex()
                .h_full()
                .min_w_0()
                .overflow_hidden()
                .when(compact || pane == Pane::Diff, |view| view.flex_1())
                .when(!compact && pane != Pane::Diff, |view| {
                    view.w(relative(if pane == Pane::History { 0.22 } else { 0.26 }))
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

    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let mut bar = h_flex().gap_1().min_w_0().w_full().flex_none();
        if compact(window) {
            for (index, pane) in [Pane::History, Pane::Files, Pane::Diff]
                .into_iter()
                .enumerate()
            {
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
        bar.child(div().flex_1())
            .child(
                icon_button("refresh-history", IconName::RotateCw, ui::t("Refresh")).on_click(
                    cx.listener(|dialog, _, window, cx| {
                        dialog.focus.focus(window, cx);
                        dialog.refresh(cx);
                    }),
                ),
            )
            .child(
                icon_button("clear-history", IconName::Trash, ui::t("Clear history"))
                    .disabled(!self.allowed(Action::Clear))
                    .on_click(cx.listener(|dialog, _, window, cx| {
                        dialog.review(Action::Clear, window, cx)
                    })),
            )
    }

    fn confirmation(&self, action: Action, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let text = match action {
            Action::Clear => ui::t(
                "Clear all local history for this worktree? This cannot be undone. Project files will not change.",
            ),
            Action::Restore if self.selection.whole => ui::t(
                "Restore and save this entire Java refactoring? All listed file operations will be applied.",
            ),
            Action::Restore => ui::t(
                "Restore the selected files to their editors? Review the changes before saving.",
            ),
        };
        let mut content = v_flex()
            .debug_selector(|| "history-confirmation".into())
            .w_full()
            .min_h_0()
            .flex_1()
            .p_3()
            .gap_3()
            .child(
                Icon::new(if action == Action::Clear {
                    IconName::Trash
                } else {
                    IconName::RotateCcw
                })
                .color(Color::Warning),
            )
            .child(Label::new(text).weight(FontWeight::MEDIUM));
        if action == Action::Restore {
            let paths = uniform_list(
                "history-review-list",
                self.selection.checked.len(),
                cx.processor(|dialog, range: Range<usize>, _, cx| {
                    range
                        .filter_map(|offset| {
                            let index = *dialog.selection.checked.iter().nth(offset)?;
                            let file = dialog.selection.rows.get(index)?;
                            Some(
                                h_flex()
                                    .id(("history-review", index))
                                    .w_full()
                                    .min_w_0()
                                    .h_7()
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
                                    .child(
                                        small(file.path.clone()).buffer_font(cx).truncate_start(),
                                    ),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.file_scroll)
            .size_full();
            content = content.child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(paths)
                    .vertical_scrollbar_for(&self.file_scroll, window, cx),
            );
        }
        content
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let body = v_flex().w_full().flex_1().min_h_0().gap_2().px_3().pb_2();
        match self.state {
            State::Confirm(action) => return body.child(self.confirmation(action, window, cx)),
            State::Working(_) | State::Listing => {
                return body.child(message(IconName::Clock, ui::t("Loading…"), Color::Muted));
            }
            _ => {}
        }
        let mut body = body.child(self.toolbar(window, cx));
        if self.unreadable != 0 {
            let warning = format!(
                "{} ({})",
                ui::t("Unreadable records are included in Clear History"),
                self.unreadable
            );
            body = body.child(small(warning).color(Color::Warning));
            if self.entries.is_empty() {
                return body;
            }
        }
        if self.entries.is_empty() {
            return body.child(match self.state {
                State::Error(error) => message(IconName::Warning, error, Color::Warning),
                _ => message(IconName::Clock, ui::t("No history"), Color::Muted),
            });
        }
        body = body.child(self.panes(window, cx));
        let status = match self.state {
            State::Error(error) => Some((error, Color::Error)),
            State::Ready if self.selection.available() < self.selection.rows.len() => Some((
                if self.selection.whole {
                    ui::t("A file has changed. The Java operation cannot be restored.")
                } else {
                    ui::t("Changed files are excluded from restore.")
                },
                Color::Warning,
            )),
            State::Ready if self.selection.whole => Some((
                ui::t("Java refactorings are restored and saved as a group."),
                Color::Muted,
            )),
            State::Ready => Some((
                ui::t("Restored files stay unsaved until you save them."),
                Color::Muted,
            )),
            _ => None,
        };
        body.when_some(status, |body, (text, color)| {
            body.child(small(text).color(color))
        })
    }

    fn footer(&self, cx: &Context<Self>) -> ModalFooter {
        let confirming = matches!(self.state, State::Confirm(_));
        let mut actions = h_flex().gap_2();
        if self.working() {
            return ModalFooter::new()
                .end_slot(actions.child(small(ui::t("Loading…")).color(Color::Muted)));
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
            .key_binding(KeyBinding::for_action_in(&menu::Cancel, &self.focus, cx))
            .on_click(cx.listener(|dialog, _, window, cx| dialog.dismiss(window, cx))),
        );
        if let State::Confirm(action) = self.state {
            let label = match action {
                Action::Clear => ui::t("Clear history"),
                Action::Restore if self.selection.whole => ui::t("Restore and save"),
                Action::Restore => ui::t("Restore"),
            };
            actions = actions.child(
                Button::new("history-confirm", label)
                    .style(ButtonStyle::Tinted(if action == Action::Clear {
                        TintColor::Error
                    } else {
                        TintColor::Accent
                    }))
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
            let label = format!("{}  ({})", ui::t("Restore"), self.selection.checked.len());
            actions = actions.child(
                Button::new("history-restore", label)
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .disabled(!self.allowed(Action::Restore))
                    .on_click(cx.listener(|dialog, _, window, cx| {
                        dialog.review(Action::Restore, window, cx)
                    })),
            );
        }
        ModalFooter::new().end_slot(actions)
    }
}

impl Render for LocalHistory {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self
            .root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let header = ModalHeader::new()
            .icon(Icon::new(IconName::HistoryRerun).color(Color::Muted))
            .headline(ui::t("Local History"))
            .child(small(root).truncate().color(Color::Muted));
        v_flex()
            .id("local-history")
            .debug_selector(|| "local-history-dialog".into())
            .role(Role::Dialog)
            .aria_label(ui::t("Local History"))
            .key_context("LocalHistory")
            .track_focus(&self.focus)
            .w(dialog_width(window))
            .h(px(665.).min(window.viewport_size().height * 0.76))
            .overflow_hidden()
            .elevation_3(cx)
            .on_action(
                cx.listener(|dialog, _: &menu::Cancel, window, cx| dialog.dismiss(window, cx)),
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
        let record = cx.debug_bounds("history-record-0").expect("record");
        let file = cx.debug_bounds("history-file-0").expect("file");
        let diff = cx.debug_bounds("history-diff").expect("diff");
        assert!(record.right() <= file.left() && file.right() <= diff.left());
        cx.simulate_keystrokes("space");
        cx.update(|_, cx| {
            assert!(dialog.read(cx).selection.checked.is_empty());
            assert!(!dialog.read(cx).allowed(Action::Restore));
        });
        cx.simulate_resize(gpui::size(px(465.), px(700.)));
        cx.run_until_parked();
        let bounds = cx.debug_bounds("local-history-dialog").expect("dialog");
        assert!(bounds.left() >= px(0.) && bounds.right() <= px(465.));
        assert!(cx.debug_bounds("history-file-0").is_some());
        assert!(cx.debug_bounds("history-record-0").is_none());
        cx.simulate_keystrokes("left delete");
        assert!(cx.debug_bounds("history-confirmation").is_some());
        cx.dispatch_action(menu::Confirm);
        cx.update(|_, cx| assert_eq!(dialog.read(cx).state, State::Confirm(Action::Clear)));
        cx.update(|_, cx| project.update(cx, |_, cx| cx.emit(Event::LocalHistoryChanged(tree))));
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
        assert!(cx.debug_bounds("history-confirmation").is_none());
    }
}
