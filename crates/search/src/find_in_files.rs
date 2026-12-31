mod render;
mod replace;
mod structural;

use crate::{
    NextHistoryQuery, PreviousHistoryQuery, ReplaceAll, ReplaceNext, SearchOption, SearchOptions,
    ToggleCaseSensitive, ToggleExcluded, ToggleIncludeIgnored, ToggleRegex, ToggleWholeWord,
    project_search::{QuerySeed, split_glob_patterns},
    text_finder::TextFinder,
};
use collections::HashSet;
use editor::{Editor, EditorEvent, EditorSettings, PathKey, actions::SelectAll};
use futures::StreamExt;
use gpui::{
    App, Context, DismissEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    ScrollStrategy, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions,
};
use language::{Buffer, BufferSnapshot, Point};
use picker::{MatchLocation, PreviewBackend, PreviewSource, PreviewUpdate};
use project::{
    Project, Search,
    search::{SearchInputKind, SearchQuery, SearchResult},
    search_history::SearchHistoryCursor,
};
use settings::Settings;
use std::{ops::Range, sync::Arc, time::Duration};
use ui::prelude::*;
use util::{paths::PathMatcher, rel_path::RelPath};
use workspace::{DismissDecision, ModalView, SplitDirection, Workspace};
use zed_actions::search::{
    FindContext as SearchContext, FindInDirectory, FindInFiles, FindScope as Scope,
    OpenFindInFiles, ReplaceInFiles,
};

actions!(
    search,
    [
        /// Opens the current matches in the Find tool window.
        OpenResults,
        /// Clears the scope and file filters.
        ResetFilters,
        /// Searches the current language by syntax tree and named captures.
        StructuralSearch,
        /// Previews syntax-aware edits in the current language.
        StructuralReplace,
    ]
);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &StructuralSearch, window, cx| {
            FindDialog::open(
                workspace,
                false,
                Some(OpenFindInFiles {
                    context: SearchContext::Structural,
                    ..Default::default()
                }),
                None,
                window,
                cx,
            );
        });
        workspace.register_action(|workspace, _: &StructuralReplace, window, cx| {
            FindDialog::open(
                workspace,
                true,
                Some(OpenFindInFiles {
                    context: SearchContext::Structural,
                    ..Default::default()
                }),
                None,
                window,
                cx,
            );
        });
        workspace.register_action(|workspace, _: &FindInFiles, window, cx| {
            FindDialog::open(workspace, false, None, None, window, cx);
        });
        workspace.register_action(|workspace, _: &ReplaceInFiles, window, cx| {
            FindDialog::open(workspace, true, None, None, window, cx);
        });
        workspace.register_action(|workspace, action: &OpenFindInFiles, window, cx| {
            FindDialog::open(
                workspace,
                action.replacement.is_some(),
                Some(action.clone()),
                action.directory.clone(),
                window,
                cx,
            );
        });
        workspace.register_action(|workspace, action: &FindInDirectory, window, cx| {
            FindDialog::open(
                workspace,
                action.replace,
                None,
                Some(action.clone()),
                window,
                cx,
            );
        });
    })
    .detach();
}

struct SyntaxFilter {
    restricted: bool,
    positive: bool,
    parsed: bool,
    spans: Vec<Range<usize>>,
}

impl SyntaxFilter {
    fn new(context: SearchContext, snapshot: &BufferSnapshot) -> Self {
        let mut filter = Self {
            restricted: context != SearchContext::Anywhere,
            positive: matches!(context, SearchContext::Comments | SearchContext::Strings),
            parsed: false,
            spans: Vec::new(),
        };
        if !filter.restricted {
            return filter;
        }
        // Build the protected spans once per document. Testing only the first
        // byte of a match would allow a regex to replace a whole string from
        // outside its opening quote.
        for layer in snapshot.syntax_layers() {
            filter.parsed = true;
            let mut cursor = layer.node().walk();
            'nodes: loop {
                let node = cursor.node();
                let kind = node.kind();
                let comment = kind.contains("comment");
                let string =
                    kind.contains("string") || matches!(kind, "char_literal" | "character_literal");
                if comment || string {
                    let relevant = match context {
                        SearchContext::Code => true,
                        SearchContext::Comments | SearchContext::ExceptComments => comment,
                        SearchContext::Strings | SearchContext::ExceptStrings => string,
                        SearchContext::Anywhere | SearchContext::Structural => false,
                    };
                    if relevant {
                        filter.spans.push(node.byte_range());
                    }
                } else if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'nodes;
                    }
                }
            }
        }
        filter.spans.sort_unstable_by_key(|range| range.start);
        filter.spans.dedup_by(|later, earlier| {
            if later.start < earlier.end {
                earlier.end = earlier.end.max(later.end);
                true
            } else {
                false
            }
        });
        filter
    }

    fn includes(&self, range: Range<usize>) -> bool {
        if !self.restricted {
            return true;
        }
        if !self.parsed {
            return false;
        }
        let first = self.spans.partition_point(|span| span.end <= range.start);
        let Some(span) = self.spans.get(first) else {
            return !self.positive;
        };
        if self.positive {
            span.start <= range.start && span.end >= range.end
        } else {
            span.start >= range.end && span.start != range.start
        }
    }
}

struct Filter {
    pattern: Option<Arc<language::structural::Pattern>>,
    input: String,
    context: SearchContext,
    query: SearchQuery,
}

impl Filter {
    fn includes(&self, key: &PathKey) -> bool {
        if key.sort_prefix.is_none() {
            return self.query.directory().is_none() && !self.query.filters_path();
        }
        self.query.directory().is_none_or(|directory| {
            Some(directory.worktree_id.to_proto()) == key.sort_prefix
                && key.path.starts_with(&directory.path)
        }) && (self.query.files_to_include().sources().next().is_none()
            || self.query.files_to_include().is_match(&key.path))
            && !key
                .path
                .ancestors()
                .any(|path| self.query.files_to_exclude().is_match(path))
    }
}

fn file_masks(input: &str) -> anyhow::Result<(PathMatcher, PathMatcher)> {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    let mask = |pattern: &str| -> anyhow::Result<String> {
        let pattern = pattern.replace('\\', "/");
        // PathMatcher can retain a compiled glob while dropping its invalid
        // relative-path source. An empty source list means "include everything".
        anyhow::ensure!(
            !pattern.starts_with('/')
                && !pattern.as_bytes().get(1).is_some_and(|ch| *ch == b':')
                && !pattern.split('/').any(|component| component == ".."),
            "{}",
            ui::t("Use a project-relative file mask")
        );
        let relative = RelPath::from_unix_str(&pattern)?;
        anyhow::ensure!(
            !relative.is_empty(),
            "{}",
            ui::t("Use a project-relative file mask")
        );
        Ok(if pattern.contains('/') {
            pattern
        } else {
            format!("**/{pattern}")
        })
    };
    for pattern in split_glob_patterns(input) {
        let pattern = pattern.trim();
        if let Some(negative) = pattern.strip_prefix('!') {
            anyhow::ensure!(
                !negative.trim().is_empty(),
                "{}",
                ui::t("Missing exclusion pattern")
            );
            exclude.push(mask(negative.trim())?);
        } else if !pattern.is_empty() {
            include.push(mask(pattern)?);
        }
    }
    let style = util::paths::PathStyle::Unix;
    Ok((
        PathMatcher::new(include, style)?,
        PathMatcher::new(exclude, style)?,
    ))
}

#[derive(Clone)]
struct FoundFile {
    key: PathKey,
    path: SharedString,
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
}

impl FoundFile {
    fn current(&self, cx: &App) -> bool {
        let buffer = self.buffer.read(cx);
        &buffer.version() == self.snapshot.version()
            && self.key == PathKey::for_buffer(&self.buffer, cx)
            && !buffer
                .file()
                .is_some_and(|file| file.disk_state().is_deleted())
    }
}

#[derive(Clone)]
struct Hit {
    file: usize,
    range: Range<usize>,
    point: Point,
    excluded: bool,
}

#[derive(Default)]
struct Results {
    files: Vec<FoundFile>,
    hits: Vec<Hit>,
    rows: Vec<Range<usize>>,
    selected: usize,
    excluded: usize,
}

impl Results {
    fn rebuild_rows(&mut self, replace: bool) {
        self.rows.clear();
        self.append_rows(0, replace);
    }

    fn append_rows(&mut self, start: usize, replace: bool) {
        for (index, hit) in self.hits.iter().enumerate().skip(start) {
            if !replace
                && let Some(last) = self.rows.last_mut()
                && let Some(first) = self.hits.get(last.start)
                && first.file == hit.file
                && first.point.row == hit.point.row
            {
                last.end = index + 1;
            } else {
                self.rows.push(index..index + 1);
            }
        }
    }

    fn selected_row(&self) -> usize {
        self.rows.partition_point(|row| row.end <= self.selected)
    }

    fn selected(&self) -> Option<(&FoundFile, &Hit)> {
        let hit = self.hits.get(self.selected)?;
        Some((self.files.get(hit.file)?, hit))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Empty,
    Waiting,
    Scanning,
    Ready,
    Limited,
    Incomplete,
    Invalid,
    Cancelled,
}

struct FindDialog {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    current: Option<Entity<Buffer>>,
    query: Entity<Editor>,
    replacement: Entity<Editor>,
    mask: Entity<Editor>,
    directory: Entity<Editor>,
    root: Option<u64>,
    scope: Scope,
    context: SearchContext,
    options: SearchOptions,
    replace: bool,
    preserve_case: bool,
    use_mask: bool,
    filter: Option<Filter>,
    structural_inputs: Option<structural::Inputs>,
    phase: Phase,
    error: Option<SharedString>,
    generation: usize,
    search: Option<Task<()>>,
    applying: Option<Task<()>>,
    confirming: bool,
    confirmation_focus: FocusHandle,
    results: Results,
    scroll: UniformListScrollHandle,
    preview: Arc<dyn PreviewBackend>,
    show_preview: bool,
    last_layout: Option<(gpui::Pixels, bool, bool, bool)>,
    replacement_preview: Option<(SharedString, SharedString)>,
    preview_task: Option<Task<()>>,
    history: SearchHistoryCursor,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for FindDialog {}

impl ModalView for FindDialog {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        self.search.take();
        self.applying.take();
        self.structural_inputs = None;
        self.remember(cx);
        DismissDecision::Dismiss(true)
    }
}

impl Focusable for FindDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

impl FindDialog {
    fn open(
        workspace: &mut Workspace,
        replace: bool,
        seed: Option<OpenFindInFiles>,
        directory: Option<FindInDirectory>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(dialog) = workspace.active_modal::<Self>(cx) {
            dialog.update(cx, |dialog, cx| {
                dialog.set_replace(replace, window, cx);
                if seed
                    .as_ref()
                    .is_some_and(|seed| seed.context == SearchContext::Structural)
                {
                    dialog.context = SearchContext::Structural;
                    dialog.schedule(window, cx);
                }
                dialog.focus_query(window, cx);
            });
            return;
        }
        let project = workspace.project().clone();
        let current = workspace
            .active_item(cx)
            .and_then(|item| item.act_as::<Editor>(cx))
            .and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton());
        let workspace_handle = cx.weak_entity();
        let initial = seed
            .as_ref()
            .map(|preset| QuerySeed::Query(preset.query.clone()))
            .or_else(|| TextFinder::active_item_query(workspace, window, cx))
            .or_else(|| {
                project
                    .read(cx)
                    .search_history(SearchInputKind::Query)
                    .iter()
                    .next()
                    .map(|text| QuerySeed::Query(text.to_owned()))
            });
        workspace.toggle_modal(window, cx, move |window, cx| {
            let settings = EditorSettings::get_global(cx);
            let mut options = SearchOptions::from_settings(&settings.search);
            let initial = initial
                .map(|seed| seed.into_query(options))
                .unwrap_or_default();
            if let Some(preset) = &seed {
                options.set(SearchOptions::REGEX, preset.regex);
                options.set(SearchOptions::CASE_SENSITIVE, preset.case_sensitive);
                options.set(SearchOptions::WHOLE_WORD, preset.whole_word);
                options.set(SearchOptions::INCLUDE_IGNORED, preset.include_ignored);
            } else if settings.use_smartcase_search && !initial.is_empty() {
                options.set(
                    SearchOptions::CASE_SENSITIVE,
                    initial.chars().any(char::is_uppercase),
                );
            }
            let default_path = current
                .as_ref()
                .and_then(|buffer| buffer.read(cx).file())
                .map(|file| {
                    (
                        file.worktree_id(cx).to_proto(),
                        file.path()
                            .parent()
                            .unwrap_or(RelPath::empty())
                            .as_unix_str()
                            .to_owned(),
                    )
                });
            let preset = seed.unwrap_or_default();
            let scope = if directory.is_some() {
                Scope::Directory
            } else {
                preset.scope
            };
            let (root, relative) = directory
                .map(|entry| (entry.worktree_id, entry.directory))
                .or(default_path)
                .or_else(|| {
                    project
                        .read(cx)
                        .visible_worktrees(cx)
                        .next()
                        .map(|tree| (tree.read(cx).id().to_proto(), String::new()))
                })
                .unzip();
            let mut subscriptions = Vec::new();
            if let Some(trust) = project::trusted_worktrees::TrustedWorktrees::try_get_global(cx) {
                subscriptions.push(cx.subscribe_in(
                    &trust,
                    window,
                    |dialog: &mut Self, _, event, window, cx| {
                        if let project::trusted_worktrees::TrustedWorktreesEvent::Restricted(
                            owner,
                            _,
                        ) = event
                            && *owner == dialog.project.read(cx).worktree_store().downgrade()
                        {
                            dialog.clear_structural_results(window, cx);
                        }
                    },
                ));
            }
            subscriptions.push(cx.subscribe_in(
                &project,
                window,
                |dialog: &mut Self, _, event, window, cx| {
                    if matches!(
                        event,
                        project::Event::RemoteIdChanged(_)
                            | project::Event::Closed
                            | project::Event::WorktreeRemoved(_)
                            | project::Event::WorktreeAdded(_)
                            | project::Event::WorktreePathsChanged { .. }
                    ) {
                        dialog.clear_structural_results(window, cx);
                    }
                },
            ));
            subscriptions.push(cx.observe_global_in::<settings::SettingsStore>(
                window,
                |dialog: &mut Self, window, cx| {
                    if dialog.context == SearchContext::Structural
                        && dialog.phase != Phase::Empty
                        && (dialog.confirming
                            || dialog.applying.is_some()
                            || dialog.pattern_input(cx).is_err()
                            || dialog
                                .results
                                .files
                                .iter()
                                .any(|file| !dialog.structural_current(file, cx)))
                    {
                        dialog.clear_structural_results(window, cx);
                    }
                },
            ));
            let mut field = |placeholder, value: &str, multiline, replacement| {
                let editor = cx.new(|cx| {
                    let mut editor = if multiline {
                        Editor::auto_height(1, 3, window, cx)
                    } else {
                        Editor::single_line(window, cx)
                    };
                    editor.set_use_autoclose(false);
                    editor.set_use_selection_highlight(false);
                    editor.set_offset_content(false, cx);
                    editor.set_placeholder_text(placeholder, window, cx);
                    if !value.is_empty() {
                        editor.set_text(value.to_owned(), window, cx);
                    }
                    editor
                });
                subscriptions.push(cx.subscribe_in(
                    &editor,
                    window,
                    move |this: &mut Self, editor, event, window, cx| match event {
                        EditorEvent::Edited { .. } => {
                            if replacement {
                                this.cancel_confirmation(cx);
                                this.update_replacement_preview(cx);
                                return;
                            }
                            if this.query == *editor
                                && EditorSettings::get_global(cx).use_smartcase_search
                            {
                                let text = editor.read(cx).text(cx);
                                if !text.is_empty() {
                                    this.options.set(
                                        SearchOptions::CASE_SENSITIVE,
                                        text.chars().any(char::is_uppercase),
                                    );
                                }
                            }
                            this.schedule(window, cx);
                        }
                        EditorEvent::Focused | EditorEvent::Blurred => cx.notify(),
                        _ => {}
                    },
                ));
                editor
            };
            let query = field(
                if preset.context == SearchContext::Structural {
                    ui::t("Code pattern · call($value$)")
                } else {
                    ui::t("Find")
                },
                &initial,
                true,
                false,
            );
            let replacement = field(
                ui::t("Replace"),
                preset.replacement.as_deref().unwrap_or_default(),
                true,
                true,
            );
            let mask = field(
                ui::t("*.rs, *.toml, !**/target/**"),
                preset.mask.as_deref().unwrap_or_default(),
                false,
                false,
            );
            let directory = field(
                ui::t("Project root"),
                &relative.unwrap_or_default(),
                false,
                false,
            );
            let preview = picker_preview::editor_preview(project.clone(), window, cx);
            let mut dialog = Self {
                workspace: workspace_handle,
                project,
                current,
                query,
                replacement,
                mask,
                directory,
                root,
                scope,
                context: preset.context,
                options,
                replace,
                preserve_case: preset.preserve_case,
                use_mask: preset.mask.is_some(),
                filter: None,
                structural_inputs: None,
                phase: Phase::Empty,
                error: None,
                generation: 0,
                search: None,
                applying: None,
                confirming: false,
                confirmation_focus: cx.focus_handle(),
                results: Results::default(),
                scroll: UniformListScrollHandle::new(),
                preview,
                show_preview: true,
                last_layout: None,
                replacement_preview: None,
                preview_task: None,
                history: SearchHistoryCursor::default(),
                _subscriptions: subscriptions,
            };
            dialog.focus_query(window, cx);
            dialog.schedule(window, cx);
            dialog
        });
    }

    fn preset(&self, cx: &App) -> OpenFindInFiles {
        let directory = self
            .filter
            .as_ref()
            .and_then(|filter| filter.query.directory())
            .map(|root| FindInDirectory {
                replace: self.replace,
                worktree_id: root.worktree_id.to_proto(),
                directory: root.path.as_unix_str().to_owned(),
            });
        OpenFindInFiles {
            query: self.query.read(cx).text(cx),
            replacement: self.replace.then(|| self.replacement.read(cx).text(cx)),
            case_sensitive: self.options.contains(SearchOptions::CASE_SENSITIVE),
            whole_word: self.options.contains(SearchOptions::WHOLE_WORD),
            regex: self.options.contains(SearchOptions::REGEX),
            include_ignored: self.options.contains(SearchOptions::INCLUDE_IGNORED),
            preserve_case: self.preserve_case,
            mask: self.use_mask.then(|| self.mask.read(cx).text(cx)),
            directory,
            scope: self.scope,
            context: self.context,
        }
    }

    fn focus_query(&self, window: &mut Window, cx: &mut App) {
        self.query.update(cx, |editor, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.select_all(&SelectAll, window, cx);
        });
    }

    fn set_replace(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_confirmation(cx);
        self.replace = replace;
        self.results.rebuild_rows(replace);
        self.select(self.results.selected, window, cx);
    }

    fn remember(&self, cx: &mut App) {
        let text = self.query.read(cx).text(cx);
        if text.is_empty()
            || self.phase == Phase::Invalid
            || self.context == SearchContext::Structural
        {
            return;
        }
        self.project.update(cx, |project, _| {
            let history = project.search_history_mut(SearchInputKind::Query);
            if history.iter().next() != Some(&text) {
                history.add(&mut SearchHistoryCursor::default(), text);
            }
        });
    }

    fn history(&mut self, previous: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.query.read(cx).text(cx);
        let entry = self.project.update(cx, |project, _| {
            let history = project.search_history_mut(SearchInputKind::Query);
            if previous {
                let mut entry = history.previous(&mut self.history, &text);
                if entry == Some(&text) {
                    entry = history.previous(&mut self.history, &text);
                }
                entry.map(str::to_owned)
            } else {
                history
                    .next(&mut self.history)
                    .map(str::to_owned)
                    .or_else(|| self.history.take_draft())
            }
        });
        if let Some(query) = entry {
            self.query
                .update(cx, |editor, cx| editor.set_text(query, window, cx));
            self.focus_query(window, cx);
        }
    }

    fn open_buffers(&self, cx: &App) -> Vec<Entity<Buffer>> {
        self.workspace
            .upgrade()
            .into_iter()
            .flat_map(|workspace| {
                workspace
                    .read(cx)
                    .items_of_type::<Editor>(cx)
                    .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn build_filter(
        &self,
        pattern: Option<Arc<language::structural::Pattern>>,
        cx: &App,
    ) -> anyhow::Result<Filter> {
        let root = if self.scope == Scope::Directory {
            let worktree_id = self
                .project
                .read(cx)
                .visible_worktrees(cx)
                .map(|tree| tree.read(cx).id())
                .find(|id| Some(id.to_proto()) == self.root)
                .ok_or_else(|| anyhow::anyhow!(ui::t("Choose a project root")))?;
            let path = self.directory.read(cx).text(cx).replace('\\', "/");
            let path = RelPath::from_unix_str(&path)?.into_arc();
            Some(project::ProjectPath { worktree_id, path })
        } else {
            None
        };
        let buffers = match self.scope {
            Scope::Open => Some(self.open_buffers(cx)),
            Scope::Current => Some(self.current.clone().into_iter().collect()),
            _ => None,
        };
        let (include, exclude) = if self.use_mask {
            file_masks(&self.mask.read(cx).text(cx))?
        } else {
            (PathMatcher::default(), PathMatcher::default())
        };
        let input = self.query.read(cx).text(cx);
        anyhow::ensure!(
            pattern.is_some() == (self.context == SearchContext::Structural),
            structural::invalid()
        );
        let (options, seed) = match &pattern {
            Some(pattern) => (SearchOptions::CASE_SENSITIVE, pattern.seed()),
            None => (self.options, input.as_str()),
        };
        let query = options.build_query(seed, include, exclude, false, buffers)?;
        Ok(Filter {
            input,
            pattern,
            context: self.context,
            query: if let Some(root) = root {
                query.with_directory(root)
            } else {
                query
            },
        })
    }

    fn cancel_confirmation(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        self.applying.take();
        if self.phase != Phase::Invalid {
            self.error = None;
        }
        cx.notify();
    }

    fn schedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.schedule_with_resume(None, window, cx);
    }

    fn schedule_with_resume(
        &mut self,
        resume: Option<replace::Resume>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.generation += 1;
        let generation = self.generation;
        self.cancel_confirmation(cx);
        self.search.take();
        self.filter = None;
        self.structural_inputs = None;
        self.error = None;
        self.results = Results::default();
        self.preview_task.take();
        self.replacement_preview = None;
        self.preview.clear(cx);
        if self.query.read(cx).is_empty(cx) {
            self.phase = Phase::Empty;
            return;
        }

        if self.context == SearchContext::Structural {
            self.structural_inputs = Some(structural::Inputs::capture(&self.project, window, cx));
        }
        self.phase = Phase::Waiting;
        self.search = Some(cx.spawn_in(window, async move |dialog, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(95))
                .await;
            let Ok(input) = dialog.read_with(cx, |dialog, cx| dialog.pattern_input(cx)) else {
                return;
            };
            let compiled = match input {
                Ok(Some((language, source))) => {
                    cx.background_spawn(async move {
                        language::structural::Pattern::compile(language, &source)
                            .map(|pattern| Some(Arc::new(pattern)))
                            .map_err(|_| anyhow::anyhow!(structural::invalid()))
                    })
                    .await
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            let Ok(Some((search, context, pattern))) =
                dialog.update_in(cx, |dialog, window, cx| {
                    if generation != dialog.generation {
                        return None;
                    }
                    cx.notify();
                    match compiled.and_then(|pattern| dialog.build_filter(pattern, cx)) {
                        Err(error) => {
                            dialog.phase = Phase::Invalid;
                            dialog.error = Some(error.to_string().into());
                            None
                        }
                        Ok(filter) => {
                            let context = filter.context;
                            if context == SearchContext::Structural {
                                if !dialog.structural_roots_current(cx) {
                                    dialog.invalidate_structural_results(window, cx);
                                    return None;
                                }
                                dialog.track_structural_editors(window, cx);
                            }
                            let pattern = filter.pattern.clone();
                            let search = dialog.project.update(cx, |project, cx| {
                                if context == SearchContext::Anywhere {
                                    project.search_for_text_matches(filter.query.clone(), cx)
                                } else {
                                    project.search(filter.query.clone(), cx)
                                }
                            });
                            dialog.phase = Phase::Scanning;
                            dialog.filter = Some(filter);
                            Some((search, context, pattern))
                        }
                    }
                })
            else {
                return;
            };
            let mut chunks = std::pin::pin!(search.rx.clone().ready_chunks(48));
            let mut limited = false;
            let mut seen_files = 0;
            let mut seen_hits = 0;
            let mut incomplete_syntax = false;
            while let Some(batch) = chunks.next().await {
                let mut incoming = Vec::new();
                for result in batch {
                    match result {
                        SearchResult::Buffer { buffer, ranges } => {
                            seen_files += 1;
                            let available =
                                Search::MAX_SEARCH_RESULT_RANGES.saturating_sub(seen_hits);
                            if ranges.len() > available
                                || seen_files > Search::MAX_SEARCH_RESULT_FILES
                            {
                                limited = true;
                            }
                            if available == 0 || seen_files > Search::MAX_SEARCH_RESULT_FILES {
                                break;
                            }
                            seen_hits += ranges.len();
                            if context != SearchContext::Anywhere {
                                if cx
                                    .update(|_, cx| Buffer::ensure_syntax(&buffer, cx))
                                    .is_err()
                                {
                                    return;
                                }
                                buffer
                                    .read_with(cx, |buffer, _| buffer.parsing_idle())
                                    .await;
                            }
                            incoming.push((buffer, ranges.into_iter().take(available)));
                        }
                        SearchResult::LimitReached => limited = true,
                        SearchResult::WaitingForScan | SearchResult::Searching => {}
                    }
                }
                let Ok(files) = dialog.read_with(cx, |dialog, cx| {
                    let filter = dialog.filter.as_ref()?;
                    let project = dialog.project.read(cx);
                    let multiple = project.visible_worktrees(cx).count() > 1;
                    let files = incoming
                        .into_iter()
                        .filter_map(|(buffer, ranges)| {
                            let key = PathKey::for_buffer(&buffer, cx);
                            if !filter.includes(&key) {
                                return None;
                            }
                            if let Some(pattern) = &pattern
                                && !structural::eligible(
                                    project,
                                    buffer.read(cx),
                                    pattern.language(),
                                    cx,
                                )
                            {
                                return None;
                            }
                            let snapshot = buffer.read(cx).snapshot();
                            let path = if let Some(file) = snapshot.file() {
                                if file.disk_state().is_deleted() {
                                    return None;
                                }
                                let tree = project.worktree_for_id(file.worktree_id(cx), cx)?;
                                if (!tree.read(cx).is_visible() && !filter.query.is_opened_only())
                                    || (!filter.query.include_ignored()
                                        && tree.read(cx).is_path_ignored(file.path()))
                                {
                                    return None;
                                }
                                if multiple {
                                    tree.read(cx)
                                        .root_name()
                                        .join(file.path())
                                        .display(project.path_style(cx))
                                        .into_owned()
                                } else {
                                    file.path().display(project.path_style(cx)).into_owned()
                                }
                            } else {
                                ui::t("Untitled").to_owned()
                            };
                            Some((
                                FoundFile {
                                    key,
                                    path: path.into(),
                                    buffer,
                                    snapshot,
                                },
                                ranges,
                            ))
                        })
                        .collect::<Vec<_>>();
                    (generation == dialog.generation).then_some(files)
                }) else {
                    return;
                };
                let Some(files) = files else { return };
                let pattern = pattern.clone();
                let (batch, partial) = cx
                    .background_spawn(async move {
                        let mut partial = false;
                        let batch = files
                            .into_iter()
                            .filter_map(|(file, ranges)| {
                                let snapshot = &file.snapshot;
                                if let Some(pattern) = &pattern {
                                    let hits = match structural::find(
                                        pattern,
                                        snapshot,
                                        ranges.len().saturating_add(1),
                                    ) {
                                        Ok(hits) => hits,
                                        Err(_) => {
                                            partial = true;
                                            return None;
                                        }
                                    };
                                    if hits.len() > ranges.len() {
                                        partial = true;
                                        return None;
                                    }
                                    return (!hits.is_empty()).then_some((file, hits));
                                }
                                let syntax = SyntaxFilter::new(context, snapshot);
                                let hits = ranges
                                    .filter_map(|range| {
                                        let start = snapshot.offset_for_anchor(&range.start);
                                        let end = snapshot.offset_for_anchor(&range.end);
                                        if start > end || !syntax.includes(start..end) {
                                            return None;
                                        }
                                        Some(Hit {
                                            file: 0,
                                            range: start..end,
                                            point: snapshot.offset_to_point(start),
                                            excluded: false,
                                        })
                                    })
                                    .collect::<Vec<_>>();
                                (!hits.is_empty()).then_some((file, hits))
                            })
                            .collect::<Vec<_>>();
                        (batch, partial)
                    })
                    .await;
                incomplete_syntax |= partial;
                if !batch.is_empty() {
                    let Ok(true) = dialog.update_in(cx, |dialog, window, cx| {
                        if generation != dialog.generation {
                            return false;
                        }
                        if context == SearchContext::Structural
                            && batch.iter().any(|(file, _)| {
                                !file.current(cx) || !dialog.structural_current(file, cx)
                            })
                        {
                            dialog.invalidate_structural_results(window, cx);
                            return false;
                        }
                        let start = dialog.results.hits.len();
                        for (file, mut hits) in batch {
                            if context == SearchContext::Structural {
                                dialog.watch_structural_file(&file, window, cx);
                            }
                            for hit in &mut hits {
                                hit.file = dialog.results.files.len();
                            }
                            dialog.results.files.push(file);
                            dialog.results.hits.append(&mut hits);
                        }
                        dialog.results.append_rows(start, dialog.replace);
                        let restored = resume
                            .as_ref()
                            .and_then(|resume| resume.restore(&mut dialog.results, start));
                        if start == 0 || restored.is_some() {
                            dialog.select(restored.unwrap_or(0), window, cx);
                        }
                        cx.notify();
                        true
                    }) else {
                        return;
                    };
                }
                if limited {
                    break;
                }
                smol::future::yield_now().await;
            }
            let incomplete = search.incomplete() || incomplete_syntax;
            if dialog
                .update_in(cx, |dialog, window, cx| {
                    if dialog.generation == generation {
                        if context == SearchContext::Structural
                            && (!dialog.structural_roots_current(cx)
                                || dialog.pattern_input(cx).is_err()
                                || dialog.results.files.iter().any(|file| {
                                    !file.current(cx) || !dialog.structural_current(file, cx)
                                }))
                        {
                            dialog.invalidate_structural_results(window, cx);
                            return;
                        }
                        dialog.phase = if limited {
                            Phase::Limited
                        } else if incomplete {
                            Phase::Incomplete
                        } else {
                            Phase::Ready
                        };
                        cx.notify();
                    }
                })
                .is_err()
            {
                return;
            }
        }));
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.results.hits.len() {
            return;
        }
        self.results.selected = index;
        self.scroll
            .scroll_to_item(self.results.selected_row(), ScrollStrategy::Nearest);
        if self.phase == Phase::Invalid {
            cx.notify();
            return;
        }
        if self.context == SearchContext::Structural
            && self
                .results
                .selected()
                .is_none_or(|(file, _)| !file.current(cx) || !self.structural_current(file, cx))
        {
            self.invalidate_structural_results(window, cx);
            return;
        }
        self.update_replacement_preview(cx);
        if self.show_preview
            && let Some((file, hit)) = self.results.selected()
        {
            Buffer::ensure_syntax(&file.buffer, cx);
            self.preview.update(
                PreviewUpdate {
                    source: PreviewSource::Buffer(file.buffer.clone()),
                    match_location: Some(MatchLocation {
                        anchor_range: file.snapshot.anchor_before(hit.range.start)
                            ..file.snapshot.anchor_after(hit.range.end),
                        range: hit.range.clone(),
                    }),
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    fn navigate(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.results.rows.len();
        if count == 0 {
            return;
        }
        let current = self.results.selected_row();
        let next = if backwards {
            (current + count - 1) % count
        } else {
            (current + 1) % count
        };
        if let Some(row) = self.results.rows.get(next) {
            self.select(row.start, window, cx);
        }
    }

    fn toggle_excluded(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.replace || self.phase == Phase::Invalid {
            return;
        }
        if self.confirmation_focus.is_focused(window) {
            window.focus(&self.query.focus_handle(cx), cx);
        }
        self.cancel_confirmation(cx);
        if let Some(hit) = self.results.hits.get_mut(index) {
            hit.excluded = !hit.excluded;
            if hit.excluded {
                self.results.excluded += 1;
            } else {
                self.results.excluded -= 1;
            }
        }
    }

    fn focus_next(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut fields = vec![&self.query];
        if self.replace {
            fields.push(&self.replacement);
        }
        if self.use_mask {
            fields.push(&self.mask);
        }
        if self.scope == Scope::Directory {
            fields.push(&self.directory);
        }
        let current = fields
            .iter()
            .position(|field| field.focus_handle(cx).is_focused(window))
            .unwrap_or(0);
        let step = if backwards { fields.len() - 1 } else { 1 };
        if let Some(field) = fields.get((current + step) % fields.len()) {
            window.focus(&field.focus_handle(cx), cx);
        }
    }

    fn jump(&mut self, split: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase == Phase::Invalid {
            return;
        }
        let Some((file, hit)) = self.results.selected() else {
            return;
        };
        if !file.current(cx) || !self.structural_current(file, cx) {
            self.error = Some(ui::t("Files changed. Refresh the search.").into());
            cx.notify();
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let range = hit.range.clone();
        let buffer = file.buffer.clone();
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let pane = split.then(|| {
                    workspace.split_pane(
                        workspace.active_pane().clone(),
                        SplitDirection::Right,
                        window,
                        cx,
                    )
                });
                let editor = workspace
                    .open_project_item::<Editor>(pane, buffer, true, true, true, false, window, cx);
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([editor::MultiBufferOffset(range.start)
                                ..editor::MultiBufferOffset(range.end)])
                        },
                    );
                });
            });
        });
    }
}

#[cfg(test)]
mod tests;
