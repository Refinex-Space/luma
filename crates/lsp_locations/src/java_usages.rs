mod render;
mod tree;

use collections::HashMap;
use editor::{
    Editor,
    actions::{FindUsages, OpenJavaLens},
    semantic_results,
};
use gpui::{
    Action, DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, actions,
};
use language::{Bias, Buffer, point_from_lsp};
use picker::{MatchLocation, PreviewBackend, PreviewUpdate};
use project::{
    Event, File, Location, PathChange, Project, WorktreeId, WorktreeSettings,
    java_project::{
        JavaSemanticState, JavaSymbol, JavaUsage, JavaUsageKind, JavaUsageScope, JavaUsageSnippet,
        JavaUsages,
    },
    navigation::{NavigationQuery, NavigationResults},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
use settings::{Settings as _, SettingsStore, WorktreeSettingsContent};
use std::{
    any::TypeId,
    collections::BTreeSet,
    ops::Range,
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};
use tree::{ResultTree, Row};
use ui::prelude::*;
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    Toast, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotificationId,
};

actions!(java, [ToggleUsages]);

const MAX_TABS: usize = 3;

pub(super) fn register_editor(editor: &mut Editor) {
    editor
        .register_action_renderer(|editor, window, cx| {
            if !editor.lsp_data_enabled()
                || !editor
                    .language_at(editor.selections.newest_anchor().head(), cx)
                    .is_some_and(|language| language.name() == "Java")
            {
                return;
            }
            let editor = cx.weak_entity();
            window.on_action(TypeId::of::<FindUsages>(), move |_, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let Some(editor) = editor.upgrade() else {
                    return;
                };
                let editor = editor.read(cx);
                let Some(workspace) = editor.workspace() else {
                    return;
                };
                let source = editor
                    .buffer()
                    .read(cx)
                    .text_anchor_for_position(editor.selections.newest_anchor().head(), cx);
                workspace.update(cx, |workspace, cx| {
                    show(
                        workspace,
                        source,
                        None,
                        JavaUsageKind::References,
                        window,
                        cx,
                    )
                });
            });
        })
        .detach();
}

pub(super) fn register(
    workspace: &mut Workspace,
    _: Option<&mut Window>,
    _: &mut Context<Workspace>,
) {
    workspace.register_action(|workspace, lens: &OpenJavaLens, window, cx| {
        let source = workspace
            .project()
            .read(cx)
            .buffer_store()
            .read(cx)
            .get(lens.anchor.buffer_id)
            .map(|buffer| (buffer, lens.anchor));
        show(
            workspace,
            source,
            Some(lens.server_id),
            lens.kind,
            window,
            cx,
        );
    });
}

fn editor_position(workspace: &Workspace, cx: &App) -> Option<(gpui::EntityId, text::Anchor)> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let (_, anchor) = crate::symbol_trace::cursor(editor.read(cx), cx)?;
    Some((editor.entity_id(), anchor))
}

fn show(
    workspace: &mut Workspace,
    source: Option<(Entity<Buffer>, text::Anchor)>,
    requested_server: Option<lsp::LanguageServerId>,
    kind: JavaUsageKind,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let mut unavailable = State::Unavailable;
    let query = source.and_then(|(buffer, anchor)| {
        let symbol = match project.update(cx, |project, cx| {
            project.java_symbol(buffer.clone(), anchor, cx)
        }) {
            Ok(symbol) => symbol,
            Err(_) => {
                if let Some(file) = File::from_dyn(buffer.read(cx).file()) {
                    let state = project
                        .read(cx)
                        .java_semantic_state(file.worktree_id(cx), None);
                    if matches!(
                        state,
                        JavaSemanticState::Ambiguous | JavaSemanticState::Restricted
                    ) {
                        unavailable = State::Blocked(state);
                    }
                }
                return None;
            }
        };
        if requested_server.is_some_and(|id| symbol.server_id() != id) {
            return None;
        }
        // Replacing a preview tab may close the last editor for this file.
        let registration = buffer.read(cx).file().is_some().then(|| {
            project.update(cx, |project, cx| {
                project.register_buffer_with_language_servers(&buffer, cx)
            })
        });
        let visibility = Visibility::capture(project.read(cx), symbol.worktree_id(), cx);
        Some(Query {
            symbol,
            source: buffer,
            anchor,
            initial_position: editor_position(workspace, cx),
            visibility,
            _registration: registration,
        })
    });
    let panel = workspace.panel::<JavaUsagesPanel>(cx).unwrap_or_else(|| {
        let workspace_handle = cx.weak_entity();
        let panel = cx.new(|cx| JavaUsagesPanel::new(project, workspace_handle, window, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.register_action(|workspace, _: &ToggleUsages, window, cx| {
            workspace.toggle_panel_focus::<JavaUsagesPanel>(window, cx);
        });
        panel
    });
    panel.update(cx, |panel, cx| {
        panel.start_query(query, kind, unavailable, window, cx);
    });
    workspace.focus_panel::<JavaUsagesPanel>(window, cx);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Unavailable,
    Blocked(JavaSemanticState),
    Loading,
    Ready,
    Failed,
    OpenFailed,
    Cancelled,
    Expired,
}

#[derive(Clone)]
struct Query {
    symbol: JavaSymbol,
    source: Entity<Buffer>,
    anchor: text::Anchor,
    initial_position: Option<(gpui::EntityId, text::Anchor)>,
    visibility: Visibility,
    _registration: Option<project::lsp_store::OpenLspBufferHandle>,
}

#[derive(Clone, PartialEq)]
struct Visibility {
    global: WorktreeSettings,
    local: Vec<(Arc<RelPath>, WorktreeSettingsContent)>,
    roots: BTreeSet<Arc<Path>>,
}

struct Analysis {
    sources: u64,
    trust: WorktreeTrustVersion,
    server: Weak<lsp::LanguageServer>,
    source: Option<NavigationResults>,
}

impl Analysis {
    fn capture(project: &Entity<Project>, query: &Query, cx: &App) -> Option<Self> {
        let owner = project.read(cx);
        let tree = query.symbol.worktree_id();
        let trust = TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&owner.worktree_store(), tree, cx)?;
        let server = owner
            .lsp_store()
            .read(cx)
            .language_server_for_id(query.symbol.server_id())?;
        // Generated sources and JDT class buffers have their own Java access checks.
        // For ordinary sources retain only the origin, never the entire worktree snapshot.
        let source = if query.symbol.uri().scheme() == "jdt"
            || query
                .symbol
                .uri()
                .to_file_path()
                .is_ok_and(|path| owner.is_generated_java(&path))
        {
            None
        } else {
            Some(NavigationQuery::capture(project, &query.source, cx)?.resolve([], cx)?)
        };
        Some(Self {
            sources: owner.java_source_revision(tree),
            trust,
            server: Arc::downgrade(&server),
            source,
        })
    }

    fn current(&self, project: &Project, query: &Query, cx: &App) -> bool {
        let tree = query.symbol.worktree_id();
        let store = project.lsp_store().read(cx);
        self.sources == project.java_source_revision(tree)
            && !project.is_disconnected(cx)
            && TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
                    == Some(self.trust)
            })
            && store
                .language_server_for_id(query.symbol.server_id())
                .is_some_and(|server| {
                    server.is_connected() && self.server.ptr_eq(&Arc::downgrade(&server))
                })
            && self.source.as_ref().is_none_or(|source| source.current(cx))
            && (query.symbol.uri().scheme() != "jdt"
                || store.java_class_title(&query.source).is_some())
    }
}

impl Visibility {
    fn capture(project: &Project, tree: WorktreeId, cx: &App) -> Self {
        let root = project
            .worktree_for_id(tree, cx)
            .map(|tree| tree.read(cx).abs_path());
        let roots = project
            .visible_worktrees(cx)
            .filter_map(|other| {
                let other = other.read(cx);
                (other.is_local()
                    && !other.is_single_file()
                    && other.abs_path().starts_with(root.as_ref()?))
                .then(|| other.abs_path())
            })
            .collect();
        let local = cx
            .global::<SettingsStore>()
            .local_settings(tree)
            .filter(|(_, settings)| settings.worktree != WorktreeSettingsContent::default())
            .map(|(path, settings)| (path, settings.worktree.clone()))
            .collect();
        Self {
            global: WorktreeSettings::get_global(cx).clone(),
            local,
            roots,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Preview,
    Editor,
    Split,
}

enum Preview {
    Empty,
    Ready(Arc<dyn PreviewBackend>),
    Failed,
}

fn checked_range(text: &Buffer, range: lsp::Range) -> Option<Range<text::Point>> {
    let start = point_from_lsp(range.start);
    let end = point_from_lsp(range.end);
    if range.start > range.end
        || text.clip_point_utf16(start, Bias::Left) != start.0
        || text.clip_point_utf16(end, Bias::Right) != end.0
    {
        return None;
    }
    Some(text.point_utf16_to_point(start.0)..text.point_utf16_to_point(end.0))
}

struct UsageTab {
    id: usize,
    pinned: bool,
    query: Option<Query>,
    kind: JavaUsageKind,
    state: State,
    semantics: Option<JavaSemanticState>,
    analysis: Option<Analysis>,
    tree: ResultTree,
    scroll: UniformListScrollHandle,
    preview_enabled: bool,
}

impl UsageTab {
    fn empty(id: usize, state: State) -> Self {
        Self {
            id,
            pinned: false,
            query: None,
            kind: JavaUsageKind::References,
            state,
            semantics: None,
            analysis: None,
            tree: ResultTree::default(),
            scroll: UniformListScrollHandle::new(),
            preview_enabled: false,
        }
    }

    fn current(&self, project: &Project, cx: &App) -> bool {
        let (Some(query), Some(analysis)) = (&self.query, &self.analysis) else {
            return false;
        };
        let tree = query.symbol.worktree_id();
        self.semantics == Some(project.java_semantic_state(tree, Some(query.symbol.server_id())))
            && analysis.current(project, query, cx)
            && query.visibility == Visibility::capture(project, tree, cx)
    }
}

struct JavaUsagesPanel {
    focus: FocusHandle,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    active: bool,
    compact: bool,
    tab: UsageTab,
    other_tabs: Vec<UsageTab>,
    next_id: usize,
    // Only the visible tab owns live work and source excerpts. The revision must
    // keep advancing even when returning to a previously selected tab.
    preview: Preview,
    revision: u64,
    task: Option<Task<()>>,
    navigation: Option<Task<()>>,
    snippets: HashMap<usize, Option<JavaUsageSnippet>>,
    snippet_task: Option<Task<()>>,
    snippet_range: Option<Range<usize>>,
}

impl JavaUsagesPanel {
    fn new(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_in(&project, window, |this, _, window, cx| {
            this.expire_tabs(cx);
            if this.tab.query.is_some() && this.tab.semantics != this.current_semantics(cx) {
                this.refresh(false, window, cx);
            }
        })
        .detach();
        cx.observe_global_in::<SettingsStore>(window, Self::visibility_changed)
            .detach();
        cx.subscribe_in(&project, window, |this, project, event, window, cx| {
            match event {
                Event::RemoteIdChanged(_) | Event::Closed => {
                    this.other_tabs.clear();
                    this.clear(State::Unavailable, cx);
                    return;
                }
                Event::BufferEdited { .. }
                | Event::LanguageServerRemoved(_)
                | Event::WorktreeUpdatedEntries(..)
                | Event::WorktreeAdded(_)
                | Event::WorktreeRemoved(_)
                | Event::WorktreePathsChanged { .. } => this.expire_tabs(cx),
                _ => return,
            }
            let Some(Query { symbol, .. }) = &this.tab.query else {
                return;
            };
            let tree = symbol.worktree_id();
            match event {
                Event::BufferEdited { buffer_id, .. } => {
                    let is_java = project
                        .read(cx)
                        .buffer_store()
                        .read(cx)
                        .get(*buffer_id)
                        .is_some_and(|buffer| {
                            File::from_dyn(buffer.read(cx).file()).is_some_and(|file| {
                                file.path.extension() == Some("java")
                                    && file.worktree_id(cx) == tree
                            })
                        });
                    if is_java {
                        this.refresh(true, window, cx);
                    }
                }
                Event::WorktreeUpdatedEntries(id, changes)
                    if *id == tree
                        && changes.iter().any(|(path, _, change)| {
                            *change != PathChange::Loaded && path.extension() == Some("java")
                        }) =>
                {
                    this.refresh(true, window, cx)
                }
                Event::LanguageServerRemoved(id) if *id == symbol.server_id() => {
                    this.clear(State::Unavailable, cx)
                }
                Event::WorktreeRemoved(id) if *id == tree => this.clear(State::Unavailable, cx),
                Event::WorktreeAdded(_)
                | Event::WorktreeRemoved(_)
                | Event::WorktreePathsChanged { .. } => {
                    this.visibility_changed(window, cx);
                }
                _ => {}
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == this.project.read(cx).worktree_store().downgrade()
                {
                    this.other_tabs.clear();
                    this.clear(State::Blocked(JavaSemanticState::Restricted), cx);
                }
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            project,
            workspace,
            tab: UsageTab::empty(0, State::Unavailable),
            other_tabs: Vec::new(),
            next_id: 1,
            active: false,
            compact: false,
            preview: Preview::Empty,
            revision: 0,
            task: None,
            navigation: None,
            snippets: HashMap::default(),
            snippet_task: None,
            snippet_range: None,
        }
    }

    fn start_query(
        &mut self,
        query: Option<Query>,
        kind: JavaUsageKind,
        unavailable: State,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.expire_tabs(cx);
        if self.tab.pinned && self.other_tabs.len() + 1 >= MAX_TABS {
            let Some(index) = self.other_tabs.iter().position(|tab| !tab.pinned) else {
                let workspace = self.workspace.clone();
                cx.defer(move |cx| {
                    if let Some(workspace) = workspace.upgrade() {
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<JavaUsagesPanel>(),
                                    ui::t("Close a results tab before opening more results."),
                                )
                                .autohide(),
                                cx,
                            );
                        });
                    }
                });
                return;
            };
            self.other_tabs.remove(index);
        }
        self.suspend(cx);
        let previous = std::mem::replace(&mut self.tab, UsageTab::empty(self.next_id, unavailable));
        self.next_id += 1;
        if previous.pinned {
            self.other_tabs.push(previous);
        }
        self.tab.query = query;
        self.tab.kind = kind;
        self.refresh(false, window, cx);
    }

    fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        if self.tab.pinned || self.has_results() && self.current(self.revision, cx) {
            self.tab.pinned = !self.tab.pinned;
            cx.notify();
        }
    }

    fn select_tab(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.expire_tabs(cx);
        let Some(index) = self.other_tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let tab = self.other_tabs.remove(index);
        self.suspend(cx);
        self.other_tabs.push(std::mem::replace(&mut self.tab, tab));
        self.selection_changed(window, cx);
    }

    fn close_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expire_tabs(cx);
        if let Some(tab) = self.other_tabs.pop() {
            self.stop_work(cx);
            self.tab = tab;
            self.selection_changed(window, cx);
            self.focus.focus(window, cx);
        } else {
            self.clear(State::Unavailable, cx);
            self.close(window, cx);
        }
    }

    fn expire_tabs(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let project = self.project.read(cx);
        for tab in &mut self.other_tabs {
            if tab.query.is_some() && !tab.current(project, cx) {
                *tab = UsageTab::empty(tab.id, State::Expired);
                changed = true;
            }
        }
        if self.tab.pinned && !self.tab.current(project, cx) {
            self.clear(State::Expired, cx);
        } else if changed {
            cx.notify();
        }
    }

    fn current_semantics(&self, cx: &App) -> Option<JavaSemanticState> {
        let symbol = &self.tab.query.as_ref()?.symbol;
        Some(
            self.project
                .read(cx)
                .java_semantic_state(symbol.worktree_id(), Some(symbol.server_id())),
        )
    }

    fn visibility_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expire_tabs(cx);
        let Some(query) = &mut self.tab.query else {
            return;
        };
        let next = Visibility::capture(self.project.read(cx), query.symbol.worktree_id(), cx);
        if query.visibility != next {
            query.visibility = next;
            // A newly private target can disappear without a Java file event.
            // Don't carry its selection or automatically preview the replacement.
            self.tab.preview_enabled = false;
            self.tab.tree.clear_selections();
            self.refresh(false, window, cx);
        }
    }

    fn current(&self, revision: u64, cx: &App) -> bool {
        self.active && revision == self.revision && self.tab.current(self.project.read(cx), cx)
    }

    fn has_results(&self) -> bool {
        matches!(self.tab.state, State::Ready | State::OpenFailed)
    }

    fn stop_work(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.task = None;
        self.navigation = None;
        self.preview = Preview::Empty;
        self.snippets.clear();
        self.snippet_task = None;
        self.snippet_range = None;
        cx.notify();
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.stop_work(cx);
        self.tab.analysis = None;
        self.tab
            .tree
            .set_items(JavaUsages::default(), self.tab.kind);
    }

    fn clear(&mut self, state: State, cx: &mut Context<Self>) {
        self.stop_work(cx);
        self.tab = UsageTab::empty(self.tab.id, state);
    }

    fn refresh(&mut self, edited: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(semantics) = self.current_semantics(cx) else {
            return;
        };
        if semantics == JavaSemanticState::Restricted {
            self.clear(State::Blocked(semantics), cx);
            return;
        }
        self.invalidate(cx);
        self.tab.semantics = Some(semantics);
        if !self.active || self.tab.state == State::Cancelled {
            return;
        }
        if !matches!(
            semantics,
            JavaSemanticState::Ready(_) | JavaSemanticState::Untracked
        ) {
            self.tab.state = State::Blocked(semantics);
            return;
        }
        let Some(query) = &mut self.tab.query else {
            return;
        };
        let Some(analysis) = Analysis::capture(&self.project, query, cx) else {
            self.clear(State::Expired, cx);
            return;
        };
        self.tab.analysis = Some(analysis);
        self.tab.state = State::Loading;
        // A lens can target a different anchor than the caret. Check the initiating
        // editor only for its first reply, never when revisiting a pinned query.
        let origin = query.initial_position.take();
        let symbol = query.symbol.clone();
        let project = self.project.clone();
        let kind = self.tab.kind;
        let revision = self.revision;
        self.task = Some(cx.spawn_in(window, async move |panel, cx| {
            if edited {
                cx.background_executor()
                    .timer(Duration::from_millis(320))
                    .await;
            }
            let mut result = project
                .update(cx, |project, cx| project.java_usages(&symbol, kind, cx))
                .await;
            // A multi-file didChange can precede reconciliation of JDT's working copies.
            if edited
                && result
                    .as_ref()
                    .is_ok_and(|usages| usages.project.is_empty())
            {
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;
                result = project
                    .update(cx, |project, cx| project.java_usages(&symbol, kind, cx))
                    .await;
            }
            panel
                .update_in(cx, |panel, window, cx| {
                    if !panel.current(revision, cx)
                        || origin.is_some_and(|position| {
                            panel
                                .workspace
                                .upgrade()
                                .and_then(|workspace| editor_position(workspace.read(cx), cx))
                                != Some(position)
                        })
                    {
                        if panel.revision == revision {
                            panel.clear(State::Expired, cx);
                        }
                        return;
                    }
                    panel.task = None;
                    match result {
                        Ok(usages) => {
                            panel.tab.state = State::Ready;
                            panel.tab.tree.set_items(usages, kind);
                            panel.selection_changed(window, cx);
                        }
                        Err(_) => {
                            panel.tab.state = State::Failed;
                            cx.notify();
                        }
                    }
                })
                .log_err();
        }));
    }

    fn set_kind(&mut self, kind: JavaUsageKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab.kind != kind && self.tab.query.is_some() {
            if self.tab.pinned {
                self.start_query(self.tab.query.clone(), kind, State::Unavailable, window, cx);
                return;
            }
            self.tab.kind = kind;
            self.tab.state = State::Unavailable;
            self.refresh(false, window, cx);
        }
    }

    fn queue_snippets(&mut self, range: Range<usize>, window: &Window, cx: &mut Context<Self>) {
        if self.snippet_task.is_some() || self.tab.tree.scope == Some(JavaUsageScope::Library) {
            return;
        }
        // UniformList measures a single row before rendering the visible range.
        // Coalesce both passes so one file read serves all of its visible hits.
        if self.snippet_range.replace(range).is_none() {
            cx.defer_in(window, |panel, _, cx| panel.load_snippets(cx));
        }
    }

    fn load_snippets(&mut self, cx: &mut Context<Self>) {
        let Some(range) = self.snippet_range.take() else {
            return;
        };
        let Some(query) = &self.tab.query else { return };
        let revision = self.revision;
        if !self.current(revision, cx) || !self.has_results() {
            return;
        }
        let cursor = self.tab.tree.cursor;
        let visible = std::iter::once(cursor)
            .chain(range.filter(|index| *index != cursor))
            .filter_map(|index| self.tab.tree.rows.get(index)?.project_index())
            .collect::<Vec<_>>();
        if self.snippets.len() > 128 {
            self.snippets.retain(|index, _| visible.contains(index));
        }
        let (indices, targets): (Vec<_>, Vec<_>) = visible
            .into_iter()
            .filter(|index| !self.snippets.contains_key(index))
            .take(32)
            .filter_map(|index| Some((index, self.tab.tree.items.project.get(index)?.clone())))
            .unzip();
        if targets.is_empty() {
            return;
        }
        let request = self.project.update(cx, |project, cx| {
            project.java_usage_snippets(&query.symbol, targets, cx)
        });
        self.snippet_task = Some(cx.spawn(async move |panel, cx| {
            let results = request.await;
            panel
                .update(cx, |panel, cx| {
                    if !panel.current(revision, cx) {
                        return;
                    }
                    panel.snippet_task = None;
                    // Cache missing lines too. Unavailable files should fall back to paths
                    // instead of retrying a read on every frame.
                    let lines = results
                        .log_err()
                        .unwrap_or_else(|| vec![None; indices.len()]);
                    panel.snippets.extend(indices.into_iter().zip(lines));
                    cx.notify();
                })
                .log_err();
        }));
    }

    fn set_scope(
        &mut self,
        scope: Option<JavaUsageScope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab.tree.scope != scope {
            self.tab.tree.scope = scope;
            self.tab.tree.rebuild(self.tab.kind);
            self.tab.scroll = UniformListScrollHandle::new();
            self.selection_changed(window, cx);
        }
    }

    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation = None;
        self.preview = Preview::Empty;
        if self.tab.state == State::OpenFailed {
            self.tab.state = State::Ready;
        }
        if !self.tab.tree.rows.is_empty() {
            self.tab
                .scroll
                .scroll_to_item(self.tab.tree.cursor, ScrollStrategy::Nearest);
        }
        if self.tab.preview_enabled && self.tab.tree.current().is_some() {
            self.open(Target::Preview, window, cx);
        }
        cx.notify();
    }

    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab.preview_enabled || self.tab.tree.current().is_some() {
            self.tab.preview_enabled = !self.tab.preview_enabled;
            self.selection_changed(window, cx);
        }
    }

    fn preview_buffer(
        &mut self,
        buffer: Entity<Buffer>,
        range: &Range<text::Point>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = buffer.read(cx);
        let location = MatchLocation {
            anchor_range: text.anchor_before(range.start)..text.anchor_after(range.end),
            range: text.point_to_offset(range.start)..text.point_to_offset(range.end),
        };
        let preview = picker_preview::editor_preview(self.project.clone(), window, cx);
        preview.update(PreviewUpdate::from_buffer(buffer, location), window, cx);
        self.preview = Preview::Ready(preview);
        // The editor only knows its visible line count after its first layout.
        cx.on_next_frame(window, |panel, window, cx| {
            if let Preview::Ready(preview) = &panel.preview {
                preview.adjust_to_new_size(window, cx);
            }
        });
    }

    fn open(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let revision = self.revision;
        let (Some(query), Some(usage)) = (&self.tab.query, self.tab.tree.current().cloned()) else {
            return;
        };
        if !self.current(revision, cx) {
            self.clear(State::Expired, cx);
            return;
        }
        let symbol = query.symbol.clone();
        let project = self.project.clone();
        let navigation = if usage.scope != JavaUsageScope::Library
            && !usage.generated
            && self
                .tab
                .analysis
                .as_ref()
                .is_some_and(|analysis| analysis.source.is_some())
        {
            let Some(navigation) = NavigationQuery::capture(&project, &query.source, cx) else {
                self.clear(State::Expired, cx);
                return;
            };
            Some(navigation)
        } else {
            None
        };
        let origin = (target != Target::Preview).then(|| {
            self.workspace
                .upgrade()
                .and_then(|workspace| editor_position(workspace.read(cx), cx))
        });
        self.navigation = Some(cx.spawn_in(window, async move |panel, cx| {
            if target == Target::Preview {
                // Avoid opening a class file for every row crossed by a held arrow key.
                cx.background_executor()
                    .timer(Duration::from_millis(65))
                    .await;
            }
            let result = project
                .update(cx, |project, cx| {
                    project.open_java_usage(&symbol, usage.clone(), cx)
                })
                .await;
            cx.update(|window, cx| {
                let destination = panel
                    .update(cx, |panel, cx| {
                        if panel.revision != revision || panel.tab.tree.current() != Some(&usage) {
                            return None;
                        }
                        if !panel.current(revision, cx) {
                            panel.clear(State::Expired, cx);
                            return None;
                        }
                        panel.navigation = None;
                        cx.notify();
                        let Some((location, range)) = result.ok().and_then(|buffer| {
                            let text = buffer.read(cx);
                            let range = checked_range(text, usage.range)?;
                            if usage.scope == JavaUsageScope::Library {
                                let store = project.read(cx).lsp_store().read(cx);
                                if !text.read_only() || store.java_class_title(&buffer).is_none() {
                                    return None;
                                }
                            }
                            let location = Location {
                                range: text.anchor_before(range.start)
                                    ..text.anchor_after(range.end),
                                buffer,
                            };
                            if let Some(navigation) = navigation {
                                navigation
                                    .resolve([location.clone()], cx)?
                                    .checked(cx)?
                                    .first()?;
                            }
                            Some((location, range))
                        }) else {
                            if panel.tab.preview_enabled {
                                panel.preview = Preview::Failed;
                            }
                            if target != Target::Preview {
                                panel.tab.state = State::OpenFailed;
                            }
                            return None;
                        };
                        panel.tab.state = State::Ready;
                        if panel.tab.preview_enabled && !matches!(panel.preview, Preview::Ready(_))
                        {
                            panel.preview_buffer(location.buffer.clone(), &range, window, cx);
                        }
                        Some((panel.workspace.upgrade()?, location, origin?))
                    })
                    .log_err()
                    .flatten();
                // Changing the active item can synchronously update dock focus.
                if let Some((workspace, location, origin)) = destination {
                    workspace.update(cx, |workspace, cx| {
                        if workspace.project() == &project
                            && editor_position(workspace, cx) == origin
                        {
                            semantic_results::open(
                                workspace,
                                location,
                                target == Target::Split,
                                window,
                                cx,
                            );
                        }
                    });
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn activate_row(
        &mut self,
        revision: u64,
        index: usize,
        row: Row,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A menu may outlive both the query it came from and the visible ordering.
        if self.revision != revision || self.tab.tree.rows.get(index) != Some(&row) {
            return;
        }
        self.focus.focus(window, cx);
        if self.tab.tree.cursor != index {
            self.preview = Preview::Empty;
        }
        self.tab.tree.select(index, self.tab.kind);
        if target == Target::Preview && matches!(row, Row::Hit(..)) {
            self.tab.preview_enabled = true;
            self.selection_changed(window, cx);
        } else if target == Target::Split {
            self.open(target, window, cx);
        } else {
            self.confirm(window, cx);
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Row::Group(scope)) = self.tab.tree.rows.get(self.tab.tree.cursor) {
            self.tab.tree.toggle(*scope, self.tab.kind);
            self.selection_changed(window, cx);
        } else {
            self.open(Target::Editor, window, cx);
        }
    }

    fn rerun(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(query) = &self.tab.query {
            if self.tab.state == State::Blocked(JavaSemanticState::Failed) {
                self.project.update(cx, |project, cx| {
                    project.refresh_java_project(query.symbol.worktree_id(), cx)
                });
            }
            self.tab.state = State::Unavailable;
            self.refresh(false, window, cx);
        }
    }

    fn suspend(&mut self, cx: &mut Context<Self>) {
        self.stop_work(cx);
        if self.tab.state == State::Loading {
            self.tab.state = State::Cancelled;
        }
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::Close);
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| workspace.focus_center_pane(window, cx));
            }
        });
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        if !self.focus.is_focused(window) {
            if key == "escape" {
                self.focus.focus(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        match key {
            "up" | "down" | "home" | "end" => {
                let cursor = match key {
                    "up" => self.tab.tree.cursor.saturating_sub(1),
                    "down" => self.tab.tree.cursor + 1,
                    "home" => 0,
                    _ => self.tab.tree.rows.len().saturating_sub(1),
                };
                self.tab.tree.select(cursor, self.tab.kind);
                self.selection_changed(window, cx);
            }
            "enter" | "f4" => self.confirm(window, cx),
            "left" | "right" => {
                self.set_scope(self.tab.tree.next_scope(key == "right"), window, cx)
            }
            "space" => self.toggle_preview(window, cx),
            "r" => self.set_kind(JavaUsageKind::References, window, cx),
            "i" => self.set_kind(JavaUsageKind::Implementations, window, cx),
            "f5" => self.rerun(window, cx),
            "escape" if self.tab.state == State::Loading => self.suspend(cx),
            "escape" if self.compact && self.tab.preview_enabled => self.toggle_preview(window, cx),
            "escape" => self.close(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl EventEmitter<PanelEvent> for JavaUsagesPanel {}
impl Focusable for JavaUsagesPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Panel for JavaUsagesPanel {
    fn persistent_name() -> &'static str {
        "JavaUsagesPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn activation_priority(&self) -> u32 {
        7
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(245.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::ListTree)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Java Usages"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleUsages)
    }
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            self.expire_tabs(cx);
            if !self.tab.pinned {
                self.refresh(false, window, cx);
            } else if !active {
                self.suspend(cx);
            } else if self.has_results() {
                self.selection_changed(window, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests;
