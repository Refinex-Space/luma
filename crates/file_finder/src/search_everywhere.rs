mod providers;
mod render;
mod scopes;
#[cfg(test)]
mod tests;

use std::{
    collections::VecDeque,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use collections::HashSet;
use editor::Editor;
use fuzzy_nucleo::StringMatchCandidate;
use gpui::{
    Action, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    ScrollStrategy, SharedString, Task, UniformListScrollHandle, WeakEntity, Window, prelude::*,
};
use language::{Anchor, Bias, Buffer, Point, ToOffset, ToPoint};
use picker::{MatchLocation, PreviewBackend, PreviewUpdate};
use project::{
    Project, ProjectPath, Symbol,
    symbol_index::{AnalysisVersions, ResolvedDeclaration, SymbolIndex, SymbolMatch},
};
use settings::Settings;
use util::ResultExt;
use workspace::{
    ActionContext, ActionHistorySettings, DismissDecision, MAX_RECENT_SELECTIONS, ModalView,
    SplitDirection, Workspace, item::PreviewTabsSettings, notifications::NotifyResultExt,
};
use zed_actions::{ChangeKeybinding, search};

use providers::file_query;
use scopes::SymbolScope;

type CommandName = fn(&dyn Action, &App) -> Option<SharedString>;
#[derive(Default)]
struct History {
    queries: VecDeque<(Tab, String)>,
    // Keep only stable action IDs for this workspace. Arguments can contain
    // project data, and each new search must resolve the live action again.
    actions: VecDeque<&'static str>,
}

impl History {
    fn remember(&mut self, name: &'static str) {
        self.actions.retain(|previous| *previous != name);
        self.actions.push_front(name);
        self.actions.truncate(60);
    }

    fn clear(&mut self, tab: Tab) {
        self.queries
            .retain(|(source, _)| tab != Tab::All && *source != tab);
        if matches!(tab, Tab::Actions | Tab::All) {
            self.actions.clear();
        }
    }
}

pub fn init_search_everywhere(cx: &mut App, command_name: CommandName) {
    register_search(cx, command_name, SymbolIndex::shared)
}

fn register_search(
    cx: &mut App,
    command_name: CommandName,
    make_index: impl Fn(Entity<Project>, &mut App) -> Entity<SymbolIndex> + 'static,
) {
    cx.observe_new(move |workspace: &mut Workspace, _, cx| {
        let history = cx.new(|cx: &mut Context<History>| {
            cx.observe_global::<settings::SettingsStore>(|history, cx| {
                if !ActionHistorySettings::get_global(cx).use_command_history
                    && !history.actions.is_empty()
                {
                    history.actions.clear();
                    cx.notify();
                }
            })
            .detach();
            History::default()
        });
        let index = make_index(workspace.project().clone(), cx);
        register::<search::SearchEverywhere>(workspace, Tab::All, command_name, &history, &index);
        register::<search::FindClass>(workspace, Tab::Classes, command_name, &history, &index);
        register::<search::FindFile>(workspace, Tab::Files, command_name, &history, &index);
        register::<search::FindSymbol>(workspace, Tab::Symbols, command_name, &history, &index);
        register::<search::FindAction>(workspace, Tab::Actions, command_name, &history, &index);
        register::<search::FindText>(workspace, Tab::Text, command_name, &history, &index);
    })
    .detach();
}

fn register<A: Action>(
    workspace: &mut Workspace,
    tab: Tab,
    command_name: CommandName,
    history: &Entity<History>,
    index: &Entity<SymbolIndex>,
) {
    let history = history.clone();
    let index = index.clone();
    workspace.register_action(move |workspace, _: &A, window, cx| {
        if let Some(modal) = workspace.active_modal::<SearchEverywhere>(cx) {
            modal.update(cx, |modal, cx| {
                if tab == Tab::All {
                    modal.toggle_scope(window, cx);
                } else {
                    modal.switch_to(tab, window, cx);
                }
            });
            return;
        }
        if workspace.has_active_modal(window, cx) && !workspace.hide_modal(window, cx) {
            return;
        }

        let focus = window
            .focused(cx)
            .unwrap_or_else(|| workspace.focus_handle(cx));
        let handle = cx.weak_entity();
        let history = history.clone();
        let index = index.clone();
        let project = workspace.project().clone();
        let active_path = workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx));
        let mut recent = workspace
            .recent_navigation_history(Some(MAX_RECENT_SELECTIONS), cx)
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        // The file just left is usually a more useful first choice than the current one.
        recent.sort_by_key(|path| Some(path) == active_path.as_ref());
        let buffers = workspace
            .items_of_type::<Editor>(cx)
            .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton())
            .chain(
                project
                    .read(cx)
                    .opened_buffers(cx)
                    .into_iter()
                    .filter(|buffer| buffer.read(cx).is_dirty()),
            )
            .collect::<Vec<_>>();

        let action_context = workspace.capture_action_context(&focus, window, cx);
        workspace.toggle_modal::<SearchEverywhere, _>(window, cx, move |window, cx| {
            // Capture the actions before focus moves to the query editor. Its own bindings
            // must never replace those of the original pane (including terminal panes).
            let mut commands = window
                .available_actions(cx)
                .into_iter()
                .filter_map(|action| {
                    let name = command_name(&*action, cx)?;
                    Some(Command { name, action })
                })
                .collect::<Vec<_>>();
            commands.sort_unstable_by(|left, right| left.name.cmp(&right.name));
            let command_candidates = commands
                .iter()
                .enumerate()
                .map(|(index, command)| StringMatchCandidate::new(index, command.name.clone()))
                .collect::<Vec<_>>()
                .into();

            let input = cx.new(|cx| Editor::single_line(window, cx));
            cx.subscribe_in(&input, window, |this, input, event, window, cx| {
                if let editor::EditorEvent::BufferEdited = event {
                    this.query = input.read(cx).text(cx);
                    this.refresh(window, cx);
                }
            })
            .detach();

            let mut subscriptions = vec![cx.observe_in(
                &index,
                window,
                |this: &mut SearchEverywhere, _, window, cx| {
                    if !this.check_scope(cx) {
                        return;
                    }
                    if this
                        .hits
                        .iter()
                        .any(|hit| !hit.target.is_current(this.project.read(cx), cx))
                    {
                        this.prune_symbols(window, cx);
                    } else if this.search.index_task.is_some()
                        && this
                            .search
                            .server_versions
                            .as_ref()
                            .is_some_and(|versions| versions.matches(this.index.read(cx)))
                    {
                        // The current answer can already contain the desired symbol.
                        // Let it finish, then cover every arrival with one fresh snapshot.
                        this.search.index_changed = true;
                        return;
                    }
                    this.search_index(window, cx);
                },
            )];
            subscriptions.push(cx.observe_in(&history, window, |this, _, window, cx| {
                if this.tab == Tab::Actions && this.query.is_empty() {
                    this.refresh(window, cx);
                }
            }));
            subscriptions.push(cx.observe_in(&project, window, |this, _, _, cx| {
                this.check_scope(cx);
            }));
            subscriptions.push(cx.observe_global_in::<settings::SettingsStore>(
                window,
                |this, window, cx| {
                    // Policy changes can precede updated directory flags.
                    this.scope_menu.hide(cx);
                    this.prune_symbols(window, cx);
                },
            ));
            subscriptions.push(cx.subscribe_in(
                &project,
                window,
                |this: &mut SearchEverywhere, _, event, window, cx| {
                    if !this.check_scope(cx) {
                        return;
                    }
                    if let project::Event::BufferEdited { buffer_id, .. } = event {
                        if !this.documents.contains_key(buffer_id)
                            && let Some(buffer) =
                                this.project.read(cx).buffer_for_id(*buffer_id, cx)
                            && buffer.read(cx).file().is_some()
                        {
                            this.watch_document(&buffer, window, cx);
                            this.document_changed(&buffer, window, cx);
                        }
                    } else if let project::Event::WorktreeUpdatedEntries(root, changes) = event {
                        for (path, _, kind) in changes.iter() {
                            if !matches!(kind, project::PathChange::Loaded) {
                                this.search.invalidated_paths.insert(ProjectPath {
                                    worktree_id: *root,
                                    path: path.clone(),
                                });
                            }
                        }
                        this.prune_symbols(window, cx);
                    } else if matches!(event, project::Event::WorktreeRemoved(_)) {
                        this.prune_symbols(window, cx);
                    }
                },
            ));
            let buffer_store = project.read(cx).buffer_store().clone();
            subscriptions.push(cx.subscribe_in(
                &buffer_store,
                window,
                |this: &mut SearchEverywhere, _, event, window, cx| {
                    if let project::buffer_store::BufferStoreEvent::BufferDropped(id) = event
                        && this.documents.remove(id).is_some()
                    {
                        this.search_index(window, cx);
                    }
                },
            ));
            let mut modal = SearchEverywhere {
                known_roots: Default::default(),
                index,
                _subscriptions: subscriptions,
                preview_task: None,
                workspace: handle,
                history,
                project,
                action_context,
                input,
                active_path,
                recent,
                documents: Default::default(),
                command_name,
                commands,
                command_candidates,
                tab,
                query: String::new(),
                filters: Filters::default(),
                scope_menu: Default::default(),
                show_filters: false,
                preview: None,
                hits: Vec::new(),
                selected: 0,
                moved: false,
                scroll: UniformListScrollHandle::new(),
                search: Session::default(),
                error: None,
                truncated: false,
            };
            for buffer in buffers {
                modal.watch_document(&buffer, window, cx);
            }
            modal.refresh(window, cx);
            modal
        });
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Tab {
    All,
    Classes,
    Files,
    Symbols,
    Actions,
    Text,
}

impl Tab {
    const TABS: [Self; 6] = [
        Self::All,
        Self::Classes,
        Self::Files,
        Self::Symbols,
        Self::Actions,
        Self::Text,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => ui::t("All"),
            Self::Classes => ui::t("Classes"),
            Self::Files => ui::t("Files"),
            Self::Symbols => ui::t("Symbols"),
            Self::Actions => ui::t("Actions"),
            Self::Text => ui::t("Text"),
        }
    }
}

#[derive(Default)]
struct Filters {
    include_external: bool,
    symbol_scope: Option<SymbolScope>,
    disabled: HashSet<Tab>,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
}

#[derive(Default)]
struct Session {
    cancelled: Arc<AtomicBool>,
    index_hits: Vec<Hit>,
    server_hits: Vec<Hit>,
    tasks: Vec<Task<()>>,
    completed: usize,
    index_task: Option<Task<()>>,
    server_versions: Option<AnalysisVersions>,
    server_task: Option<Task<()>>,
    index_pending: bool,
    index_changed: bool,
    index_generation: usize,
    invalidated_paths: HashSet<ProjectPath>,
    confirm_when_ready: Option<bool>,
    unassignable_action: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Batch {
    Complete,
    Text,
    Server,
    Index,
}

impl Session {
    fn pending(&self) -> bool {
        self.index_pending || self.server_task.is_some() || self.completed < self.tasks.len()
    }

    fn merged_symbols(
        &self,
        limit: usize,
        current: impl Fn(&Hit) -> bool,
    ) -> impl Iterator<Item = Hit> {
        // The providers finish independently. Merge their sorted runs lazily so
        // duplicates never consume slots and new index segments can displace LSP hits.
        let mut local = self.index_hits.iter().peekable();
        let mut server = self.server_hits.iter().peekable();
        let mut seen = HashSet::default();
        std::iter::from_fn(move || match (local.peek(), server.peek()) {
            (Some(left), Some(right)) if left.compare_symbols(right).is_gt() => server.next(),
            (Some(_), _) => local.next(),
            (None, _) => server.next(),
        })
        .filter(move |hit| current(hit) && seen.insert(hit.key()))
        .take(limit)
        .cloned()
        .enumerate()
        .map(|(ordinal, mut hit)| {
            hit.rank.1 = ordinal;
            hit
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Nucleo workers run outside the foreground task and can still be matching.
        self.cancelled.store(true, Ordering::Release);
    }
}

struct Command {
    name: SharedString,
    action: Box<dyn Action>,
}

#[derive(Clone)]
enum Target {
    File(ProjectPath),
    Symbol(Arc<Symbol>, Option<Arc<project::Entry>>, AnalysisVersions),
    Indexed(Arc<SymbolMatch>, AnalysisVersions),
    Buffer {
        buffer: Entity<Buffer>,
        range: Range<Anchor>,
    },
    Action(usize),
}

impl Target {
    fn matches_server_buffer(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        let Target::Symbol(symbol, revision, _) = self else {
            return false;
        };
        let project::lsp_store::SymbolLocation::InProject(path) = &symbol.path else {
            return true;
        };
        let buffer = buffer.read(cx);
        !buffer.is_dirty()
            && !buffer.has_conflict()
            && buffer.file().is_some_and(|file| {
                !file.disk_state().is_deleted()
                    && !file.is_private()
                    && revision
                        .as_ref()
                        .is_some_and(|entry| file.disk_state().mtime() == entry.mtime)
                    && ProjectPath::from_file(file.as_ref(), cx) == *path
            })
    }

    fn in_scope(&self, scope: Option<&SymbolScope>) -> bool {
        scope.is_none_or(|scope| match self {
            Target::Indexed(matched, _) => scope.contains(&matched.symbol.path),
            Target::Symbol(symbol, ..) => scope.accepts(symbol),
            _ => false,
        })
    }

    fn is_current(&self, project: &Project, cx: &App) -> bool {
        match self {
            Target::Indexed(matched, versions) => {
                versions.is_current(matched.symbol.path.worktree_id, project, cx)
            }
            Target::Symbol(symbol, _, versions) => versions.is_current_symbol(symbol, project, cx),
            _ => true,
        }
    }
}

#[derive(Clone)]
struct Hit {
    tab: Tab,
    title: SharedString,
    detail: SharedString,
    location: SharedString,
    positions: Vec<usize>,
    target: Target,
    rank: (u8, usize),
    symbol_score: f64,
}

impl Hit {
    fn symbol_position(&self) -> Option<(&ProjectPath, language::PointUtf16)> {
        match &self.target {
            Target::Indexed(matched, _) => Some((&matched.symbol.path, matched.symbol.point)),
            Target::Symbol(symbol, ..) => match &symbol.path {
                project::lsp_store::SymbolLocation::InProject(path) => {
                    Some((path, symbol.range.start.0))
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn compare_symbols(&self, other: &Self) -> std::cmp::Ordering {
        self.rank
            .0
            .cmp(&other.rank.0)
            .then_with(|| other.symbol_score.total_cmp(&self.symbol_score))
            .then_with(|| self.title.cmp(&other.title))
            .then_with(|| self.symbol_position().cmp(&other.symbol_position()))
            .then_with(|| self.location.cmp(&other.location))
            .then_with(|| {
                matches!(self.target, Target::Symbol(..))
                    .cmp(&matches!(other.target, Target::Symbol(..)))
            })
    }

    fn key(&self) -> (Tab, SharedString, SharedString, usize) {
        let discriminator = match &self.target {
            Target::Indexed(matched, _) => matched.symbol.point.column as usize,
            Target::Symbol(symbol, ..) => symbol.range.start.0.column as usize,
            // The command table is fixed for this modal. Two actions can share a label and name.
            Target::Action(index) => *index,
            _ => 0,
        };
        (
            self.tab,
            self.location.clone(),
            self.title.clone(),
            discriminator,
        )
    }

    fn preview(&self, project: &Project, cx: &App) -> Option<PreviewUpdate> {
        match &self.target {
            Target::File(path) => Some(PreviewUpdate::from_path(project.absolute_path(path, cx)?)),
            Target::Symbol(..) => None,
            Target::Buffer { buffer, range } => {
                let snapshot = buffer.read(cx).as_text_snapshot();
                Some(PreviewUpdate::from_buffer(
                    buffer.clone(),
                    MatchLocation {
                        anchor_range: range.clone(),
                        range: range.start.to_offset(snapshot)..range.end.to_offset(snapshot),
                    },
                ))
            }
            Target::Indexed(..) | Target::Action(_) => None,
        }
    }
}

struct SearchEverywhere {
    known_roots: Arc<HashSet<Arc<std::path::Path>>>,
    index: Entity<SymbolIndex>,
    _subscriptions: Vec<gpui::Subscription>,
    preview_task: Option<Task<()>>,
    workspace: WeakEntity<Workspace>,
    history: Entity<History>,
    project: Entity<Project>,
    action_context: ActionContext,
    input: Entity<Editor>,
    active_path: Option<ProjectPath>,
    recent: Vec<ProjectPath>,
    documents:
        std::collections::BTreeMap<language::BufferId, (WeakEntity<Buffer>, gpui::Subscription)>,
    command_name: CommandName,
    commands: Vec<Command>,
    command_candidates: Arc<[StringMatchCandidate]>,
    tab: Tab,
    query: String,
    filters: Filters,
    scope_menu: ui::PopoverMenuHandle<ui::ContextMenu>,
    show_filters: bool,
    preview: Option<Arc<dyn PreviewBackend>>,
    hits: Vec<Hit>,
    selected: usize,
    moved: bool,
    scroll: UniformListScrollHandle,
    search: Session,
    error: Option<SharedString>,
    truncated: bool,
}

impl ModalView for SearchEverywhere {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        self.search = Session::default();
        self.preview_task.take();
        self.preview = None;
        self._subscriptions.clear();
        self.documents.clear();
        if self.filters.include_external {
            self.index
                .update(cx, |index, cx| index.include_ignored(false, cx));
        }
        if !self.query.trim().is_empty() {
            self.history.update(cx, |history, _| {
                history
                    .queries
                    .retain(|(tab, query)| *tab != self.tab || *query != self.query);
                history.queries.push_front((self.tab, self.query.clone()));
                history.queries.truncate(60);
            });
        }
        DismissDecision::Dismiss(true)
    }
}

impl EventEmitter<DismissEvent> for SearchEverywhere {}

impl Focusable for SearchEverywhere {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl SearchEverywhere {
    fn switch_to(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != tab {
            let previous = self.include_external();
            self.tab = tab;
            let include = self.include_external();
            if include != previous {
                self.index
                    .update(cx, |index, cx| index.include_ignored(include, cx));
            }
            self.show_filters = false;
            self.refresh(window, cx);
        }
        window.focus(&self.focus_handle(cx), cx);
    }

    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = Tab::TABS.len() as isize;
        let index = (self.tab as isize + step).rem_euclid(count) as usize;
        if let Some(tab) = Tab::TABS.get(index) {
            self.switch_to(*tab, window, cx);
        }
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.hits.len() {
            return;
        }
        self.moved = true;
        self.search.confirm_when_ready = None;
        if self.selected != index {
            self.search.unassignable_action = None;
        }
        self.selected = index;
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        self.update_preview(window, cx);
        cx.notify();
    }

    fn step(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.hits.is_empty() {
            let index = (self.selected as isize + delta).rem_euclid(self.hits.len() as isize);
            self.select(index as usize, window, cx);
        }
    }

    fn toggle_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_scope(None, !self.include_external(), window, cx);
    }

    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preview_task.take();
        if self.preview.take().is_none() {
            self.preview = Some(picker_preview::editor_preview(
                self.project.clone(),
                window,
                cx,
            ));
            self.update_preview(window, cx);
        }
        cx.notify();
    }

    fn update_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preview_task.take();
        if !self.check_scope(cx) {
            return;
        }
        if let Some(preview) = &self.preview {
            let Some(hit) = self
                .hits
                .get(self.selected)
                .filter(|hit| self.hit_current(hit, cx))
            else {
                preview.clear(cx);
                return;
            };
            if let Target::Symbol(symbol, ..) = &hit.target {
                let request = self.search.cancelled.clone();
                let key = hit.key();
                let preview = preview.clone();
                let symbol = symbol.clone();
                preview.clear(cx);
                let open = self.project.update(cx, |project, cx| {
                    project.open_buffer_for_symbol(&symbol, cx)
                });
                self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
                    let Some(buffer) = open.await.log_err() else {
                        return;
                    };
                    this.update_in(cx, |this, window, cx| {
                        if !Arc::ptr_eq(&request, &this.search.cancelled) || !this.check_scope(cx) {
                            return;
                        }
                        let Some(hit) = this.hits.get(this.selected) else {
                            return;
                        };
                        if hit.key() != key
                            || !matches!(&hit.target, Target::Symbol(current, ..) if Arc::ptr_eq(current, &symbol))
                            || !this.hit_current(hit, cx)
                            || !hit.target.matches_server_buffer(&buffer, cx)
                        {
                            return;
                        }
                        let snapshot = buffer.read(cx).text_snapshot();
                        let start = snapshot.clip_point_utf16(symbol.range.start, Bias::Left);
                        let end = snapshot.clip_point_utf16(symbol.range.end, Bias::Left);
                        let highlight = MatchLocation {
                            anchor_range: snapshot.anchor_before(start)..snapshot.anchor_after(end),
                            range: snapshot.point_utf16_to_offset(start)
                                ..snapshot.point_utf16_to_offset(end),
                        };
                        preview.update(PreviewUpdate::from_buffer(buffer, highlight), window, cx);
                    })
                    .log_err();
                }));
                return;
            }
            if let Some(Target::Indexed(symbol, versions)) =
                self.hits.get(self.selected).map(|hit| &hit.target)
            {
                let project = self.project.clone();
                let include_ignored = self.include_external();
                let scope = self.scope().cloned();
                let request = self.search.cancelled.clone();
                let symbol = symbol.clone();
                let versions = versions.clone();
                let index = self.index.clone();
                let preview = preview.clone();
                preview.clear(cx);
                self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(45))
                        .await;
                    let Ok(target) = resolve_indexed(
                        &project,
                        &index,
                        symbol,
                        &versions,
                        include_ignored,
                        scope.as_ref(),
                        cx,
                    )
                    .await
                    else {
                        return;
                    };
                    this.update_in(cx, |this, window, cx| {
                        if !Arc::ptr_eq(&request, &this.search.cancelled) || !this.check_scope(cx) {
                            return;
                        }
                        let Some(range) = target.current_range(cx) else {
                            return;
                        };
                        let buffer = target.buffer();
                        let location = MatchLocation {
                            anchor_range: buffer.read(cx).anchor_range_inside(range.clone()),
                            range,
                        };
                        preview.update(
                            PreviewUpdate::from_buffer(buffer.clone(), location),
                            window,
                            cx,
                        );
                    })
                    .log_err();
                }));
                return;
            }
            let update = hit.preview(self.project.read(cx), cx);
            if let Some(update) = update {
                preview.update(update, window, cx);
            } else {
                preview.clear(cx);
            }
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = Session::default();
        self.error = None;
        self.truncated = false;
        self.hits.clear();
        self.moved = false;
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.update_preview(window, cx);

        if !self.scope_current(cx) {
            return;
        }
        let query = self.query.trim().to_owned();
        let commands_only = query.strip_prefix('/').is_some_and(|command| {
            self.tab == Tab::Actions || (self.tab == Tab::All && !command.contains('/'))
        });
        let enabled = |tab| {
            self.tab == tab || (self.tab == Tab::All && !self.filters.disabled.contains(&tab))
        };
        let files = enabled(Tab::Files);
        let classes = enabled(Tab::Classes);
        let symbols = enabled(Tab::Symbols);
        let actions = enabled(Tab::Actions);
        let text = enabled(Tab::Text);
        if commands_only {
            self.search_actions(query.trim_start_matches('/').trim(), window, cx);
        } else {
            if files {
                self.search_files(&query, window, cx);
            }
            if (classes || symbols) && (!query.is_empty() || self.tab != Tab::All) {
                self.index.read(cx).prioritize(&query);
                self.search_index(window, cx);
            }
            if actions && (!query.is_empty() || self.tab == Tab::Actions) {
                self.search_actions(&query, window, cx);
            }
            if text && !self.query.is_empty() {
                self.search_text(window, cx);
            }
        }
        cx.notify();
    }

    fn watch_document(
        &mut self,
        buffer: &Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = buffer.read(cx).remote_id();
        self.documents.entry(id).or_insert_with(|| {
            let subscription = cx.subscribe_in(
                buffer,
                window,
                |this, buffer, event, window, cx| match event {
                    language::BufferEvent::Reparsed => this.search_index(window, cx),
                    language::BufferEvent::Edited { .. }
                    | language::BufferEvent::FileHandleChanged
                    | language::BufferEvent::Reloaded
                    | language::BufferEvent::LanguageChanged(_) => {
                        this.document_changed(&buffer, window, cx);
                    }
                    _ => {}
                },
            );
            (buffer.downgrade(), subscription)
        });
    }

    fn document_changed(
        &mut self,
        buffer: &Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = buffer.read(cx).file() {
            self.search
                .invalidated_paths
                .insert(ProjectPath::from_file(file.as_ref(), cx));
            self.prune_symbols(window, cx);
        }
        self.search_index(window, cx);
    }

    fn prune_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.check_scope(cx) {
            return;
        }
        let previous = self.hits.get(self.selected).map(Hit::key);
        let project = self.project.read(cx);
        let scope = self.scope().cloned();
        let include = self.include_external();
        let retain = |hit: &Hit| {
            hit.target.in_scope(scope.as_ref())
                && symbol_is_current(
                    hit,
                    &self.search.invalidated_paths,
                    &self.known_roots,
                    project,
                    include,
                    cx,
                )
        };
        self.hits.retain(retain);
        if previous != self.hits.get(self.selected).map(Hit::key) {
            self.selected = previous
                .and_then(|key| self.hits.iter().position(|hit| hit.key() == key))
                .unwrap_or_default();
            self.update_preview(window, cx);
        }
        cx.notify();
    }

    fn hit_current(&self, hit: &Hit, cx: &App) -> bool {
        hit.target.in_scope(self.scope())
            && symbol_is_current(
                hit,
                &self.search.invalidated_paths,
                &self.known_roots,
                self.project.read(cx),
                self.include_external(),
                cx,
            )
    }

    fn receive(
        &mut self,
        cancelled: &Arc<AtomicBool>,
        hits: Vec<Hit>,
        batch: Batch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Arc::ptr_eq(cancelled, &self.search.cancelled) || !self.check_scope(cx) {
            return;
        }
        if batch == Batch::Complete {
            self.search.completed += 1;
        }
        self.merge(hits, batch, window, cx);
    }

    fn merge(&mut self, hits: Vec<Hit>, batch: Batch, window: &mut Window, cx: &mut Context<Self>) {
        let old_selection = self.hits.get(self.selected).map(Hit::key);
        let symbols = matches!(batch, Batch::Index | Batch::Server);
        // An empty service response can retire an older batch. Without an
        // earlier batch, it only completes the request and need not rebuild
        // hundreds of rows already checked by the index.
        let replaced = match batch {
            Batch::Index => !self.search.index_hits.is_empty(),
            Batch::Server => !self.search.server_hits.is_empty(),
            _ => false,
        };
        if replaced || !hits.is_empty() {
            if symbols {
                if batch == Batch::Index {
                    self.search.index_hits = hits;
                } else {
                    self.search.server_hits = hits;
                }
                self.hits
                    .retain(|hit| !matches!(hit.target, Target::Indexed(..) | Target::Symbol(..)));
                let ranked = self
                    .search
                    .merged_symbols(self.symbol_limit(), |hit| {
                        // Hidden candidates may have gone stale since their provider
                        // finished. Revalidate only the prefix needed to fill the list.
                        (batch == Batch::Index && matches!(hit.target, Target::Indexed(..)))
                            || self.hit_current(hit, cx)
                    })
                    .collect::<Vec<_>>();
                self.hits.extend(ranked);
            } else {
                self.hits.extend(hits);
            }
            self.hits
                .sort_by_key(|hit| (hit.rank, !matches!(hit.target, Target::Indexed(..))));
            let mut seen = HashSet::default();
            self.hits.retain(|hit| seen.insert(hit.key()));
            if self.moved
                && let Some(previous) = &old_selection
            {
                self.selected = self
                    .hits
                    .iter()
                    .position(|hit| &hit.key() == previous)
                    .unwrap_or(0);
                self.scroll
                    .scroll_to_item(self.selected, ScrollStrategy::Nearest);
            }
            if old_selection != self.hits.get(self.selected).map(Hit::key) {
                self.update_preview(window, cx);
            }
        }
        if !self.search.pending()
            && let Some(secondary) = self.search.confirm_when_ready.take()
        {
            self.confirm(secondary, window, cx);
        }
        cx.notify();
    }

    fn visible_action(&self, index: usize, cx: &App) -> Option<&dyn Action> {
        let action = self.commands.get(index)?.action.as_ref();
        (self.command_name)(action, cx)?;
        Some(action)
    }

    fn current_action(&self, index: usize, window: &Window, cx: &App) -> Option<&dyn Action> {
        let action = self.visible_action(index, cx)?;
        self.action_context
            .is_current(action, window, cx)
            .then_some(action)
    }

    fn action_unavailable_reason(
        &self,
        index: usize,
        window: &Window,
        cx: &App,
    ) -> Option<&'static str> {
        let Some(action) = self.visible_action(index, cx) else {
            return Some(ui::t("This action is no longer available"));
        };
        self.action_context.unavailable_reason(action, window, cx)
    }

    fn dismiss_and_dispatch(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        dispatch: impl FnOnce(&ActionContext, &mut Window, &mut App) + 'static,
    ) {
        let context = self.action_context.clone();
        window.focus(&context.focus, cx);
        cx.emit(DismissEvent);
        // Let the modal close before opening another one. Window::dispatch_action can fall back
        // to the root node if the original editor disappears while dismissal is pending.
        window.defer(cx, move |window, cx| {
            if context.focus.is_focused(window) {
                dispatch(&context, window, cx);
            }
        });
    }

    fn confirm_action(
        &mut self,
        index: usize,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus_handle(cx).is_focused(window) {
            return;
        }
        let Some(action) = self.current_action(index, window, cx) else {
            cx.notify();
            return;
        };
        let request = if secondary {
            let Some(request) = ChangeKeybinding::for_action(
                action,
                &self.action_context.focus,
                &self.action_context.key_contexts,
                window,
                cx,
            ) else {
                self.search.unassignable_action = Some(index);
                cx.notify();
                return;
            };
            Some(request)
        } else {
            if self
                .action_context
                .unavailable_reason(action, window, cx)
                .is_some()
            {
                cx.notify();
                return;
            }
            None
        };
        let command_name = self.command_name;
        let history = self.history.clone();
        let action = action.boxed_clone();
        self.dismiss_and_dispatch(window, cx, move |context, window, cx| {
            let action = action.as_ref();
            if command_name(action, cx).is_none() {
                return;
            }
            if let Some(request) = request {
                if context.is_current(action, window, cx) {
                    request.dispatch_if_current(action, &context.focus, window, cx);
                }
            } else if context.unavailable_reason(action, window, cx).is_none() {
                if ActionHistorySettings::get_global(cx).use_command_history {
                    history.update(cx, |history, _| history.remember(action.name()));
                }
                context.focus.dispatch_action(action, window, cx);
            }
        });
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.check_scope(cx) {
            return;
        }
        let Some(hit) = self.hits.get(self.selected) else {
            if self.search.pending() {
                self.search.confirm_when_ready = Some(secondary);
            }
            return;
        };
        self.search.confirm_when_ready = None;
        if !self.hit_current(hit, cx) {
            self.prune_symbols(window, cx);
            return;
        }
        if let Target::Action(index) = hit.target {
            return self.confirm_action(index, secondary, window, cx);
        }

        let target = hit.target.clone();
        let split = secondary;
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let allow_preview = PreviewTabsSettings::get_global(cx).enable_preview_from_file_finder;
        let query = self.query.clone();
        let scope = self.scope().cloned();
        let include_ignored = self.include_external();
        let index = self.index.clone();
        cx.emit(DismissEvent);
        cx.spawn_in(window, async move |_, cx| {
            let outcome = async {
                match target {
                    Target::File(path) => {
                        let item = workspace
                            .update_in(cx, |workspace, window, cx| {
                                if split {
                                    workspace.split_path_preview(
                                        path,
                                        allow_preview,
                                        Some(SplitDirection::Right),
                                        window,
                                        cx,
                                    )
                                } else {
                                    workspace.open_path_preview(
                                        path,
                                        None,
                                        true,
                                        allow_preview,
                                        true,
                                        window,
                                        cx,
                                    )
                                }
                            })?
                            .await?;
                        if let Some(editor) = item.downcast::<Editor>() {
                            editor.update_in(cx, |editor, window, cx| {
                                if let Some(buffer) = editor.buffer().read(cx).as_singleton()
                                    && let Some(range) = file_query(&query)
                                        .selection_range(&buffer.read(cx).snapshot())
                                {
                                    editor.go_to_singleton_buffer_range(range, window, cx);
                                }
                            })?;
                        }
                    }
                    Target::Indexed(symbol, versions) => {
                        #[cfg(test)]
                        {
                            tests::jump_step("dispatch");
                            tests::before_jump_phase(tests::JumpPhase::Opening).await;
                        }
                        let project =
                            workspace.read_with(cx, |workspace, _| workspace.project().clone());
                        let target = resolve_indexed(
                            &project,
                            &index,
                            symbol,
                            &versions,
                            include_ignored,
                            scope.as_ref(),
                            cx,
                        )
                        .await?;
                        #[cfg(test)]
                        tests::before_jump_phase(tests::JumpPhase::Selecting).await;
                        workspace.update_in(cx, |workspace, window, cx| {
                            anyhow::ensure!(
                                scope.as_ref().is_none_or(
                                    |scope| scope.current(workspace.project().read(cx), cx)
                                ),
                                "{}",
                                ui::t("This search scope is no longer available.")
                            );
                            let range = target.current_range(cx).ok_or_else(|| {
                                anyhow::anyhow!(ui::t("Declaration changed. Search again."))
                            })?;
                            let buffer = target.buffer().clone();
                            let snapshot = buffer.read(cx).as_text_snapshot();
                            let points = snapshot.offset_to_point(range.start)
                                ..snapshot.offset_to_point(range.end);
                            open_buffer(workspace, buffer, points, split, window, cx);
                            anyhow::Ok(())
                        })??;
                    }
                    Target::Symbol(ref symbol, ref revision, _) => {
                        anyhow::ensure!(
                            workspace.read_with(cx, |workspace, cx| target
                                .is_current(workspace.project().read(cx), cx)
                                && scope.as_ref().is_none_or(|scope| scope
                                    .current(workspace.project().read(cx), cx)
                                    && scope.accepts(symbol))),
                            "{}",
                            ui::t("Declaration changed. Search again.")
                        );
                        let buffer = workspace
                            .update(cx, |workspace, cx| {
                                workspace.project().update(cx, |project, cx| {
                                    project.open_buffer_for_symbol(symbol, cx)
                                })
                            })
                            .await?;
                        workspace.update_in(cx, |workspace, window, cx| {
                            anyhow::ensure!(
                                target.is_current(workspace.project().read(cx), cx)
                                    && scope.as_ref().is_none_or(|scope| scope
                                        .current(workspace.project().read(cx), cx)
                                        && scope.accepts(symbol)),
                                "{}",
                                ui::t("Declaration changed. Search again.")
                            );
                            if let project::lsp_store::SymbolLocation::InProject(path) =
                                &symbol.path
                            {
                                anyhow::ensure!(
                                    target.matches_server_buffer(&buffer, cx)
                                        && revision.as_deref()
                                            == workspace
                                                .project()
                                                .read(cx)
                                                .entry_for_path(path, cx)
                                        && project::symbol_index::can_navigate(
                                            workspace.project().read(cx),
                                            path,
                                            include_ignored,
                                            cx
                                        ),
                                    "{}",
                                    ui::t("Declaration changed. Search again.")
                                );
                            }
                            let snapshot = buffer.read(cx).as_text_snapshot();
                            let position = snapshot.point_utf16_to_point(
                                snapshot.clip_point_utf16(symbol.range.start, Bias::Left),
                            );
                            open_buffer(workspace, buffer, position..position, split, window, cx);
                            anyhow::Ok(())
                        })??;
                    }
                    Target::Buffer { buffer, range } => {
                        workspace.update_in(cx, |workspace, window, cx| {
                            let snapshot = buffer.read(cx).as_text_snapshot();
                            let range =
                                range.start.to_point(snapshot)..range.end.to_point(snapshot);
                            open_buffer(workspace, buffer, range, split, window, cx);
                        })?;
                    }
                    Target::Action(_) => {}
                }
                anyhow::Ok(())
            }
            .await;
            outcome.notify_workspace_async_err(workspace.downgrade(), cx);
        })
        .detach();
    }
}

fn open_buffer(
    workspace: &mut Workspace,
    buffer: Entity<Buffer>,
    range: Range<Point>,
    split: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let pane = split.then(|| workspace.adjacent_pane(window, cx));
    let editor =
        workspace.open_project_item::<Editor>(pane, buffer, true, true, true, false, window, cx);
    #[cfg(test)]
    tests::jump_step("activate");
    editor.update(cx, |editor, cx| {
        editor.go_to_singleton_buffer_range(range, window, cx);
        #[cfg(test)]
        tests::jump_step("select");
    });
}

async fn resolve_indexed(
    project: &Entity<Project>,
    index: &Entity<SymbolIndex>,
    matched: Arc<SymbolMatch>,
    versions: &AnalysisVersions,
    include_ignored: bool,
    scope: Option<&SymbolScope>,
    cx: &mut gpui::AsyncWindowContext,
) -> anyhow::Result<ResolvedDeclaration> {
    let stale = ui::t("Declaration changed. Search again.");
    let symbol = &matched.symbol;
    let buffer = project
        .update(cx, |project, cx| {
            anyhow::ensure!(
                matched.is_current(project, cx)
                    && versions.is_current(symbol.path.worktree_id, project, cx)
                    && scope.is_none_or(
                        |scope| scope.current(project, cx) && scope.contains(&symbol.path)
                    )
                    && project::symbol_index::can_navigate(
                        project,
                        &symbol.path,
                        include_ignored,
                        cx
                    ),
                "{stale}"
            );
            if let Some(buffer) = project.get_open_buffer(&symbol.path, cx) {
                return Ok(Task::ready(Ok(buffer)));
            }
            anyhow::Ok(project.open_buffer(symbol.path.clone(), cx))
        })?
        .await?;
    #[cfg(test)]
    tests::jump_step("open");
    anyhow::ensure!(
        project.read_with(cx, |project, cx| scope.is_none_or(|scope| scope
            .current(project, cx)
            && scope.contains(&symbol.path))
            && versions.is_current(symbol.path.worktree_id, project, cx)),
        "{stale}"
    );
    let target = index
        .update(cx, |index, cx| {
            index.resolve_in_buffer(symbol.clone(), buffer, include_ignored, cx)
        })
        .await?
        .ok_or_else(|| anyhow::anyhow!("{stale}"))?;
    #[cfg(test)]
    tests::jump_step(if target.reused_index {
        "verify"
    } else {
        "resolve"
    });
    Ok(target)
}

fn was_project_file(
    symbol: &Symbol,
    roots: &HashSet<Arc<std::path::Path>>,
    project: &Project,
    cx: &App,
) -> bool {
    matches!(&symbol.path, project::lsp_store::SymbolLocation::OutsideProject { abs_path, .. }
        if roots.iter().any(|root| project.path_style(cx).starts_with(abs_path, root)))
}

fn symbol_is_current(
    hit: &Hit,
    invalidated: &HashSet<ProjectPath>,
    roots: &HashSet<Arc<std::path::Path>>,
    project: &Project,
    include_ignored: bool,
    cx: &App,
) -> bool {
    if !hit.target.is_current(project, cx) {
        return false;
    }
    if let Target::Indexed(matched, _) = &hit.target {
        return matched.is_current(project, cx)
            && project::symbol_index::can_navigate(
                project,
                &matched.symbol.path,
                include_ignored,
                cx,
            );
    }
    if let Target::Symbol(symbol, ..) = &hit.target
        && was_project_file(symbol, roots, project, cx)
    {
        return false;
    }
    if let Target::Symbol(symbol, revision, _) = &hit.target
        && let project::lsp_store::SymbolLocation::InProject(path) = &symbol.path
    {
        return !invalidated.contains(path)
            && revision.as_deref() == project.entry_for_path(path, cx)
            && project::symbol_index::can_navigate(project, path, include_ignored, cx)
            && !project
                .get_open_buffer(path, cx)
                .is_some_and(|buffer| buffer.read(cx).is_dirty());
    }
    true
}
