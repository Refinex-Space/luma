mod render;
mod tree;

use collections::HashMap;
use editor::{
    Editor, SelectionEffects,
    actions::{FindUsages, OpenJavaLens},
    scroll::Autoscroll,
};
use gpui::{
    Action, DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, actions,
};
use language::{Bias, Buffer, point_from_lsp};
use picker::{MatchLocation, PreviewBackend, PreviewUpdate};
use project::{
    Event, File, PathChange, Project, WorktreeId, WorktreeSettings,
    java_project::{
        JavaSemanticState, JavaSymbol, JavaUsage, JavaUsageKind, JavaUsageScope, JavaUsageSnippet,
        JavaUsages,
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::{Settings as _, SettingsStore, WorktreeSettingsContent};
use std::{any::TypeId, collections::BTreeSet, ops::Range, path::Path, sync::Arc, time::Duration};
use tree::{ResultTree, Row};
use ui::prelude::*;
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(java, [ToggleUsages]);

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
            anchor,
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
        panel.clear(unavailable, cx);
        panel.query = query;
        panel.kind = kind;
        panel.refresh(false, window, cx);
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
}

struct Query {
    symbol: JavaSymbol,
    anchor: text::Anchor,
    visibility: Visibility,
    _registration: Option<project::lsp_store::OpenLspBufferHandle>,
}

#[derive(PartialEq)]
struct Visibility {
    global: WorktreeSettings,
    local: Vec<(Arc<RelPath>, WorktreeSettingsContent)>,
    roots: BTreeSet<Arc<Path>>,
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
}

enum Preview {
    Empty,
    Ready(Arc<dyn PreviewBackend>),
    Failed,
}

fn checked_range(text: &Buffer, range: lsp::Range) -> Option<Range<text::Point>> {
    let start = point_from_lsp(range.start);
    let end = point_from_lsp(range.end);
    if text.clip_point_utf16(start, Bias::Left) != start.0
        || text.clip_point_utf16(end, Bias::Right) != end.0
    {
        return None;
    }
    Some(text.point_utf16_to_point(start.0)..text.point_utf16_to_point(end.0))
}

struct JavaUsagesPanel {
    focus: FocusHandle,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    query: Option<Query>,
    kind: JavaUsageKind,
    active: bool,
    state: State,
    semantics: Option<JavaSemanticState>,
    tree: ResultTree,
    scroll: UniformListScrollHandle,
    compact: bool,
    preview_enabled: bool,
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
            if this.query.is_some() && this.semantics != this.current_semantics(cx) {
                this.refresh(false, window, cx);
            }
        })
        .detach();
        cx.observe_global_in::<SettingsStore>(window, Self::visibility_changed)
            .detach();
        cx.subscribe_in(&project, window, |this, project, event, window, cx| {
            let Some(Query { symbol, .. }) = &this.query else {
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
                Event::RemoteIdChanged(_) | Event::Closed => this.clear(State::Unavailable, cx),
                _ => {}
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == this.project.read(cx).worktree_store().downgrade()
                {
                    this.clear(State::Blocked(JavaSemanticState::Restricted), cx);
                }
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            project,
            workspace,
            query: None,
            kind: JavaUsageKind::References,
            active: false,
            state: State::Unavailable,
            semantics: None,
            tree: ResultTree::default(),
            scroll: UniformListScrollHandle::new(),
            compact: false,
            preview_enabled: false,
            preview: Preview::Empty,
            revision: 0,
            task: None,
            navigation: None,
            snippets: HashMap::default(),
            snippet_task: None,
            snippet_range: None,
        }
    }

    fn current_semantics(&self, cx: &App) -> Option<JavaSemanticState> {
        let symbol = &self.query.as_ref()?.symbol;
        Some(
            self.project
                .read(cx)
                .java_semantic_state(symbol.worktree_id(), Some(symbol.server_id())),
        )
    }

    fn visibility_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(query) = &mut self.query else { return };
        let next = Visibility::capture(self.project.read(cx), query.symbol.worktree_id(), cx);
        if query.visibility != next {
            query.visibility = next;
            // A newly private target can disappear without a Java file event.
            // Don't carry its selection or automatically preview the replacement.
            self.preview_enabled = false;
            self.tree.clear_selections();
            self.refresh(false, window, cx);
        }
    }

    fn current(&self, revision: u64, cx: &App) -> bool {
        self.active
            && revision == self.revision
            && self.query.is_some()
            && self.semantics == self.current_semantics(cx)
    }

    fn has_results(&self) -> bool {
        matches!(self.state, State::Ready | State::OpenFailed)
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        self.task = None;
        self.navigation = None;
        self.preview = Preview::Empty;
        self.snippets.clear();
        self.snippet_task = None;
        self.snippet_range = None;
        self.tree.set_items(JavaUsages::default(), self.kind);
        cx.notify();
    }

    fn clear(&mut self, state: State, cx: &mut Context<Self>) {
        self.invalidate(cx);
        self.state = state;
        self.query = None;
        self.semantics = None;
        self.preview_enabled = false;
        self.tree = ResultTree::default();
        self.scroll = UniformListScrollHandle::new();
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
        self.semantics = Some(semantics);
        if !self.active || self.state == State::Cancelled {
            return;
        }
        if !matches!(
            semantics,
            JavaSemanticState::Ready(_) | JavaSemanticState::Untracked
        ) {
            self.state = State::Blocked(semantics);
            return;
        }
        let Some(query) = &self.query else { return };
        self.state = State::Loading;
        let symbol = query.symbol.clone();
        let project = self.project.clone();
        let kind = self.kind;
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
                    if !panel.current(revision, cx) {
                        return;
                    }
                    panel.task = None;
                    match result {
                        Ok(usages) => {
                            panel.state = State::Ready;
                            panel.tree.set_items(usages, kind);
                            panel.selection_changed(window, cx);
                        }
                        Err(_) => {
                            panel.state = State::Failed;
                            cx.notify();
                        }
                    }
                })
                .log_err();
        }));
    }

    fn set_kind(&mut self, kind: JavaUsageKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind != kind && self.query.is_some() {
            self.kind = kind;
            self.state = State::Unavailable;
            self.refresh(false, window, cx);
        }
    }

    fn queue_snippets(&mut self, range: Range<usize>, window: &Window, cx: &mut Context<Self>) {
        if self.snippet_task.is_some() || self.tree.scope == Some(JavaUsageScope::Library) {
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
        let Some(query) = &self.query else { return };
        let revision = self.revision;
        if !self.current(revision, cx) || !self.has_results() {
            return;
        }
        let cursor = self.tree.cursor;
        let visible = std::iter::once(cursor)
            .chain(range.filter(|index| *index != cursor))
            .filter_map(|index| self.tree.rows.get(index)?.project_index())
            .collect::<Vec<_>>();
        if self.snippets.len() > 128 {
            self.snippets.retain(|index, _| visible.contains(index));
        }
        let (indices, targets): (Vec<_>, Vec<_>) = visible
            .into_iter()
            .filter(|index| !self.snippets.contains_key(index))
            .take(32)
            .filter_map(|index| Some((index, self.tree.items.project.get(index)?.clone())))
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
        if self.tree.scope != scope {
            self.tree.scope = scope;
            self.tree.rebuild(self.kind);
            self.scroll = UniformListScrollHandle::new();
            self.selection_changed(window, cx);
        }
    }

    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation = None;
        self.preview = Preview::Empty;
        if self.state == State::OpenFailed {
            self.state = State::Ready;
        }
        if !self.tree.rows.is_empty() {
            self.scroll
                .scroll_to_item(self.tree.cursor, ScrollStrategy::Nearest);
        }
        if self.preview_enabled && self.tree.current().is_some() {
            self.open(Target::Preview, window, cx);
        }
        cx.notify();
    }

    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview_enabled || self.tree.current().is_some() {
            self.preview_enabled = !self.preview_enabled;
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
        if !self.current(revision, cx) {
            self.refresh(false, window, cx);
            return;
        }
        let (Some(query), Some(usage)) = (&self.query, self.tree.current().cloned()) else {
            return;
        };
        let symbol = query.symbol.clone();
        let project = self.project.clone();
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
                        if !panel.current(revision, cx) || panel.tree.current() != Some(&usage) {
                            return None;
                        }
                        panel.navigation = None;
                        cx.notify();
                        let Some((buffer, range)) = result.ok().and_then(|buffer| {
                            let range = checked_range(buffer.read(cx), usage.range)?;
                            Some((buffer, range))
                        }) else {
                            if panel.preview_enabled {
                                panel.preview = Preview::Failed;
                            }
                            if target == Target::Editor {
                                panel.state = State::OpenFailed;
                            }
                            return None;
                        };
                        panel.state = State::Ready;
                        if panel.preview_enabled && !matches!(panel.preview, Preview::Ready(_)) {
                            panel.preview_buffer(buffer.clone(), &range, window, cx);
                        }
                        if target == Target::Preview {
                            return None;
                        }
                        Some((panel.workspace.upgrade()?, buffer, range))
                    })
                    .log_err()
                    .flatten();
                // Changing the active item can synchronously update dock focus.
                if let Some((workspace, buffer, range)) = destination {
                    let editor = workspace.update(cx, |workspace, cx| {
                        workspace.open_project_item::<Editor>(
                            None, buffer, true, true, true, true, window, cx,
                        )
                    });
                    editor.update(cx, |editor, cx| {
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::center()).unfold(),
                            window,
                            cx,
                            |selections| selections.select_ranges([range]),
                        );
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
        if self.revision != revision || self.tree.rows.get(index) != Some(&row) {
            return;
        }
        self.focus.focus(window, cx);
        if self.tree.cursor != index {
            self.preview = Preview::Empty;
        }
        self.tree.select(index, self.kind);
        if target == Target::Preview && matches!(row, Row::Hit(..)) {
            self.preview_enabled = true;
            self.selection_changed(window, cx);
        } else {
            self.confirm(window, cx);
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Row::Group(scope)) = self.tree.rows.get(self.tree.cursor) {
            self.tree.toggle(*scope, self.kind);
            self.selection_changed(window, cx);
        } else {
            self.open(Target::Editor, window, cx);
        }
    }

    fn rerun(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(query) = &self.query {
            if self.state == State::Blocked(JavaSemanticState::Failed) {
                self.project.update(cx, |project, cx| {
                    project.refresh_java_project(query.symbol.worktree_id(), cx)
                });
            }
            self.state = State::Unavailable;
            self.refresh(false, window, cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.invalidate(cx);
        self.state = State::Cancelled;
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
                    "up" => self.tree.cursor.saturating_sub(1),
                    "down" => self.tree.cursor + 1,
                    "home" => 0,
                    _ => self.tree.rows.len().saturating_sub(1),
                };
                self.tree.select(cursor, self.kind);
                self.selection_changed(window, cx);
            }
            "enter" | "f4" => self.confirm(window, cx),
            "left" | "right" => self.set_scope(self.tree.next_scope(key == "right"), window, cx),
            "space" => self.toggle_preview(window, cx),
            "r" => self.set_kind(JavaUsageKind::References, window, cx),
            "i" => self.set_kind(JavaUsageKind::Implementations, window, cx),
            "f5" => self.rerun(window, cx),
            "escape" if self.state == State::Loading => self.cancel(cx),
            "escape" if self.compact && self.preview_enabled => self.toggle_preview(window, cx),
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
            self.refresh(false, window, cx);
        }
    }
}

#[cfg(test)]
mod tests;
