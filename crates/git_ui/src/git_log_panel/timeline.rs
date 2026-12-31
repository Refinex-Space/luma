use super::*;
use crate::git_graph::{
    CopyCommitSha, FocusNextTabStop, FocusPreviousTabStop, FocusSearch, OpenCommitView,
};
use crate::{commit_view::CommitView, git_timestamp::format_git_date};
use futures::{StreamExt as _, stream};
use git::repository::TimelineCommit;
use gpui::{ClickEvent, ClipboardItem};
use project::git_store::timeline::{TimelineCursor, TimelinePage, TimelineQuery, TimelineSession};
use project::worktree_store::{WorktreeStore, WorktreeStoreEvent};
use settings::GitDateStyle;
use std::collections::BTreeMap;
use time::OffsetDateTime;
use ui::HighlightedLabel;
use util::ResultExt as _;

const PAGE: usize = 150;

struct Entry {
    root: RepositoryId,
    name: SharedString,
    commit: TimelineCommit,
}

impl Entry {
    fn new(root: RepositoryId, name: SharedString, commit: TimelineCommit) -> Self {
        Self { root, name, commit }
    }

    fn key(&self) -> (RepositoryId, Oid) {
        (self.root, self.commit.sha)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Search,
    Refresh,
    Older,
}

enum Update {
    First(TimelineCommit),
    Complete(anyhow::Result<TimelinePage>),
}

#[derive(Default)]
pub(super) struct Timeline {
    search: Option<Entity<Editor>>,
    scroll: UniformListScrollHandle,
    rows: Vec<Entry>,
    highlights: Vec<String>,
    selected: Option<usize>,
    preferred: Option<(RepositoryId, Oid)>,
    per_repository: usize,
    cursors: BTreeMap<RepositoryId, TimelineCursor>,
    failed: BTreeMap<RepositoryId, SharedString>,
    session: TimelineSession,
    generation: u64,
    total: usize,
    pending: BTreeMap<RepositoryId, Option<Oid>>,
    loading: Option<Task<()>>,
}

impl Timeline {
    fn label(&self, text: SharedString) -> HighlightedLabel {
        let mut indices = Vec::new();
        if !self.highlights.is_empty() {
            // Lowercasing can expand a single character. Only byte offsets in
            // the original label are valid for GPUI text highlights.
            let lower = text.to_lowercase();
            let mut ranges = self
                .highlights
                .iter()
                .flat_map(|term| {
                    lower
                        .match_indices(term)
                        .take(64)
                        .map(|(start, part)| start..start + part.len())
                })
                .collect::<Vec<_>>();
            ranges.sort_unstable_by_key(|range| range.start);
            let mut ranges = ranges.into_iter().peekable();
            let mut start = 0;
            for (offset, character) in text.char_indices() {
                while ranges.peek().is_some_and(|range| range.end <= start) {
                    ranges.next();
                }
                let Some(range) = ranges.peek() else { break };
                let end = start + character.to_lowercase().map(char::len_utf8).sum::<usize>();
                if end > range.start {
                    indices.push(offset);
                }
                start = end;
            }
        }
        HighlightedLabel::new(text, indices).size(LabelSize::Small)
    }

    fn selected_row(&self) -> Option<&Entry> {
        self.row(self.selected?)
    }

    fn row(&self, index: usize) -> Option<&Entry> {
        self.rows.get(index)
    }

    fn select(&mut self, index: usize) {
        if let Some(entry) = self.rows.get(index) {
            self.preferred = Some(entry.key());
            self.selected = Some(index);
        }
    }

    fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.loading = None;
        self.pending.clear();
    }

    pub(super) fn cancel(&mut self) {
        self.stop();
        self.session = Default::default();
        self.preferred = self.selected_row().map(Entry::key).or(self.preferred);
        self.rows = Vec::new();
        self.cursors.clear();
        self.failed.clear();
        self.selected = None;
    }

    pub(super) fn search_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.search.as_ref().map(|search| search.focus_handle(cx))
    }

    pub(super) fn invalidate(&mut self, event: &GitStoreEvent) {
        match event {
            GitStoreEvent::RepositoryUpdated(id, _, _) | GitStoreEvent::RepositoryRemoved(id) => {
                self.session.invalidate(*id)
            }
            _ => {}
        }
    }

    fn begin(&mut self, kind: Request) -> u64 {
        self.stop();
        if kind == Request::Search {
            self.per_repository = PAGE;
            self.preferred = None;
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        } else {
            self.preferred = self.selected_row().map(Entry::key).or(self.preferred);
            self.per_repository = self.per_repository.max(PAGE);
        }
        if kind == Request::Older {
            self.per_repository = self.per_repository.saturating_add(PAGE);
        } else {
            self.rows.clear();
            self.selected = None;
            self.cursors.clear();
            self.failed.clear();
        }
        self.generation
    }

    fn visible_anchor(&self) -> Option<(usize, (RepositoryId, Oid))> {
        if self.rows.is_empty() {
            return None;
        }
        let state = self.scroll.0.borrow();
        let index = if let Some(position) = &state.deferred_scroll_to_item {
            if !matches!(position.strategy, ScrollStrategy::Top) {
                return None;
            }
            position.item_index
        } else {
            let height = state.last_item_size?.contents.height / self.rows.len() as f32;
            if height <= px(0.) {
                return None;
            }
            (-state.base_handle.offset().y / height).floor() as usize
        };
        (index > 0).then_some((index, self.row(index)?.key()))
    }

    fn first_match(
        &mut self,
        generation: u64,
        root: RepositoryId,
        name: SharedString,
        commit: TimelineCommit,
    ) {
        if self.generation != generation {
            return;
        }
        let anchor = self.visible_anchor();
        let Some(slot) = self.pending.get_mut(&root) else {
            return;
        };
        if slot.is_some() {
            return;
        }
        *slot = Some(commit.sha);
        self.rows.push(Entry::new(root, name, commit));
        self.sort(anchor);
    }

    fn publish(
        &mut self,
        generation: u64,
        root: RepositoryId,
        name: SharedString,
        page: Option<TimelinePage>,
    ) {
        if self.generation != generation {
            return;
        }
        let anchor = self.visible_anchor();
        if self.pending.remove(&root).flatten().is_some() {
            self.rows.retain(|row| row.root != root);
        }
        self.cursors.remove(&root);
        if let Some(page) = page {
            self.failed.remove(&root);
            if let Some(cursor) = page.next {
                self.cursors.insert(root, cursor);
            }
            self.rows.extend(
                page.commits
                    .into_iter()
                    .map(|commit| Entry::new(root, name.clone(), commit)),
            );
        } else {
            self.failed.insert(root, name);
            self.rows.retain(|row| row.root != root);
            self.session.invalidate(root);
        }
        self.sort(anchor);
    }

    fn sort(&mut self, anchor: Option<(usize, (RepositoryId, Oid))>) {
        // The same object can appear in two roots, including linked worktrees.
        self.rows.sort_unstable_by(|a, b| {
            b.commit
                .timestamp
                .cmp(&a.commit.timestamp)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.root.cmp(&b.root))
                .then_with(|| a.commit.sha.as_bytes().cmp(b.commit.sha.as_bytes()))
        });
        self.selected = self
            .preferred
            .and_then(|target| self.rows.iter().position(|entry| entry.key() == target))
            .or_else(|| (!self.rows.is_empty()).then_some(0));
        // A later page in one repository may sort above the reader's
        // viewport in another. Selection and scroll position are independent.
        if let Some((previous, key)) = anchor
            && let Some(current) = self.rows.iter().position(|row| row.key() == key)
        {
            if previous != current {
                self.scroll
                    .scroll_to_item_strict(current, ScrollStrategy::Top);
            }
        } else if let Some(selected) = self.selected {
            self.scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
        }
    }
}

impl GitLogPanel {
    pub(super) fn on_timeline_metadata(
        &mut self,
        _: Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        cx: &mut Context<Self>,
    ) {
        if !self.active || self.active_tab != GitTab::Timeline {
            return;
        }
        let WorktreeStoreEvent::WorktreeUpdatedGitRepositories(_, changes) = event else {
            return;
        };
        let mut restart = false;
        for (&id, repository) in self.git_store.read(cx).repositories() {
            let root = &repository.read(cx).work_directory_abs_path;
            if changes
                .iter()
                .any(|update| update.new_work_directory_abs_path.as_ref() == Some(root))
            {
                restart |= self.timeline.pending.contains_key(&id);
                self.timeline.session.check_references(id, cx);
            }
        }
        if restart {
            // The stream can hold the history lock until Git finishes. Retire
            // the generation before the old stream gets to publish any rows.
            self.reload_timeline(true, cx);
        }
    }

    pub(super) fn has_timeline(&self, cx: &App) -> bool {
        let store = self.git_store.read(cx);
        store.is_local() && store.repositories().len() > 1
    }

    pub(super) fn enter_timeline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.timeline.search.is_none() {
            let search = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(
                    ui::t("Repository, author, subject or hash…"),
                    window,
                    cx,
                );
                editor
            });
            cx.subscribe(&search, |this, _, event, cx| {
                if matches!(event, EditorEvent::BufferEdited)
                    && this.active
                    && this.active_tab == GitTab::Timeline
                {
                    this.query_timeline(Request::Search, true, cx);
                }
            })
            .detach();
            self.timeline.search = Some(search);
        }
        self.reload_timeline(false, cx);
    }

    pub(super) fn reload_timeline(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if !debounce {
            self.timeline.session = Default::default();
        }
        self.query_timeline(Request::Refresh, debounce, cx);
    }

    fn query_timeline(&mut self, kind: Request, debounce: bool, cx: &mut Context<Self>) {
        if kind == Request::Older
            && (self.timeline.cursors.is_empty() || self.timeline.loading.is_some())
        {
            return;
        }
        let generation = self.timeline.begin(kind);
        let store = self.git_store.read(cx);
        let names = store.display_names(cx);
        let query = self
            .timeline
            .search
            .as_ref()
            .map(|editor| editor.read(cx).text(cx))
            .unwrap_or_default();
        self.timeline.highlights = query.split_whitespace().map(str::to_lowercase).collect();
        let mut requests = Vec::new();
        let (first_matches, early) = futures::channel::mpsc::unbounded();
        self.timeline.total = store.repositories().len();
        for (&id, repository) in store.repositories() {
            let (cursor, limit) = if kind == Request::Older {
                let Some(cursor) = self.timeline.cursors.get(&id).copied() else {
                    continue;
                };
                (Some(cursor), PAGE)
            } else {
                (None, self.timeline.per_repository)
            };
            let name = names
                .get(&id)
                .cloned()
                .unwrap_or_else(|| repository.read(cx).display_name());
            let sender = first_matches.clone();
            let owner = name.clone();
            let request = self.timeline.session.page(
                repository,
                TimelineQuery::new(&name, &query, cursor, limit),
                cx,
                move |commit| {
                    if sender
                        .unbounded_send((id, owner, Update::First(commit)))
                        .is_err()
                    {
                        log::debug!("Timeline search cancelled");
                    }
                },
            );
            self.timeline.pending.insert(id, None);
            requests.push((id, name, request));
        }
        drop(first_matches);
        self.timeline.loading = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(180))
                    .await;
            }
            let executor = cx.background_executor().clone();
            // A repository with a deep match must not hold back every other root.
            let pages = stream::iter(requests)
                .map(move |(id, name, request)| {
                    executor.spawn(async move { (id, name, Update::Complete(request.await)) })
                })
                .buffer_unordered(2);
            let mut results = stream::select(early, pages);
            while let Some((id, name, result)) = results.next().await {
                let Some(panel) = this.upgrade() else { return };
                let current = panel.update(cx, |panel, cx| {
                    if panel.timeline.generation != generation
                        || !panel.active
                        || panel.active_tab != GitTab::Timeline
                    {
                        return false;
                    }
                    match result {
                        Update::First(commit) => {
                            panel.timeline.first_match(generation, id, name, commit)
                        }
                        Update::Complete(Ok(page)) => {
                            panel.timeline.publish(generation, id, name, Some(page))
                        }
                        Update::Complete(Err(_)) => {
                            log::debug!("Cannot load repository history");
                            panel.timeline.publish(generation, id, name, None);
                        }
                    }
                    cx.notify();
                    true
                });
                if !current {
                    return;
                }
            }
            this.update(cx, |panel, cx| {
                if panel.timeline.generation == generation {
                    panel.timeline.loading = None;
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn timeline_move(&mut self, direction: isize, cx: &mut Context<Self>) {
        let Some(end) = self.timeline.rows.len().checked_sub(1) else {
            return;
        };
        let index = self
            .timeline
            .selected
            .unwrap_or_default()
            .saturating_add_signed(direction)
            .min(end);
        self.timeline.select(index);
        self.timeline
            .scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn timeline_open(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.timeline.selected_row() else {
            return;
        };
        let sha = entry.commit.sha;
        let Some(repo) = self
            .git_store
            .read(cx)
            .repositories()
            .get(&entry.root)
            .cloned()
        else {
            return;
        };
        if reveal {
            repo.update(cx, |repo, cx| repo.set_as_active_repository(cx));
            self.select_tab(GitTab::Log(0), window, cx);
            self.sync_repository(window, cx);
            if let Some((current, graph)) = &self.graph
                && *current == repo
            {
                graph.update(cx, |graph, cx| graph.reveal_log_commit(sha, window, cx));
            }
        } else {
            CommitView::open(
                sha.to_string(),
                repo.downgrade(),
                self.workspace.clone(),
                Default::default(),
                window,
                cx,
            );
        }
    }

    fn timeline_row(
        &self,
        index: usize,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let entry = self.timeline.row(index)?;
        let selected = self.timeline.selected == Some(index);
        let key = entry.key();
        let generation = self.timeline.generation;
        let title = format!(
            "{} · {} · {}\n{}",
            entry.name, entry.commit.author, entry.commit.sha, entry.commit.subject
        );
        let date = OffsetDateTime::from_unix_timestamp(entry.commit.timestamp)
            .ok()
            .map(|time| format_git_date(time, GitDateStyle::Absolute, cx))
            .unwrap_or_default();
        let color = cx.theme().accents().color_for_index(entry.root.0 as u32);
        Some(
            h_flex()
                .id(("timeline-row", index))
                .role(gpui::Role::Button)
                .aria_label(title.clone())
                .debug_selector(move || format!("timeline-row-{index}"))
                .h(rems(1.72))
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .px_2()
                .gap_2()
                .cursor_pointer()
                .when(selected, |row| row.bg(cx.theme().colors().element_selected))
                .when(!selected, |row| {
                    row.hover(|style| style.bg(cx.theme().colors().element_hover))
                })
                .child(div().w(px(3.)).h_4().rounded_sm().bg(color))
                .child(
                    div()
                        .w(if compact { rems(6.) } else { rems(12.) })
                        .overflow_hidden()
                        .child(self.timeline.label(entry.name.clone()).truncate_start()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(self.timeline.label(entry.commit.subject.clone()).truncate()),
                )
                .when(!compact, |row| {
                    row.child(
                        div().w(rems(7.)).overflow_hidden().child(
                            self.timeline
                                .label(entry.commit.author.clone())
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(
                        div().w(rems(10.)).overflow_hidden().child(
                            Label::new(date)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                })
                .child(
                    self.timeline
                        .label(entry.commit.sha.display_short().into())
                        .color(Color::Muted)
                        .buffer_font(cx),
                )
                .tooltip(move |_, cx| Tooltip::simple(title.clone(), cx))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if this.timeline.generation != generation
                        || this.timeline.row(index).map(Entry::key) != Some(key)
                    {
                        return;
                    }
                    this.timeline.select(index);
                    window.focus(&this.focus_handle, cx);
                    if event.click_count() >= 2 {
                        this.timeline_open(false, window, cx);
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    pub(super) fn render_timeline(
        &self,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let timeline = &self.timeline;
        let count = timeline.rows.len();
        let compact = width < px(740.);
        let none = timeline.selected_row().is_none();
        let more = !timeline.cursors.is_empty();
        let failed = timeline
            .failed
            .values()
            .map(SharedString::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let searching = timeline
            .search
            .as_ref()
            .is_some_and(|field| !field.read(cx).is_empty(cx));
        let bar = h_flex()
            .w_full()
            .h_9()
            .px_2()
            .gap_1()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .id("timeline-search")
                    .key_context("GitTimelineSearch")
                    .debug_selector(|| "timeline-search".into())
                    .flex_1()
                    .min_w_0()
                    .h_7()
                    .gap_1()
                    .px_1p5()
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_md()
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .children(timeline.search.iter().cloned())
                    .when(searching, |field| {
                        field.child(
                            IconButton::new("timeline-clear", IconName::Close)
                                .icon_size(IconSize::Small)
                                .aria_label(ui::t("Clear search"))
                                .tooltip(Tooltip::text(ui::t("Clear search")))
                                .on_click(cx.listener(|panel, _, window, cx| {
                                    if let Some(search) = &panel.timeline.search {
                                        search.update(cx, |editor, cx| {
                                            editor.set_text("", window, cx)
                                        });
                                        window.focus(&search.focus_handle(cx), cx);
                                    }
                                })),
                        )
                    }),
            )
            .child(
                Label::new(if more {
                    format!("{count}+")
                } else {
                    count.to_string()
                })
                .color(Color::Muted)
                .size(LabelSize::Small),
            )
            .child(
                IconButton::new("timeline-refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .on_click(cx.listener(|panel, _, _, cx| panel.reload_timeline(false, cx))),
            )
            .child(
                IconButton::new("timeline-open", IconName::FileDiff)
                    .icon_size(IconSize::Small)
                    .disabled(none)
                    .aria_label(ui::t("View Diff"))
                    .tooltip(Tooltip::text(ui::t("View Diff")))
                    .on_click(
                        cx.listener(|panel, _, window, cx| panel.timeline_open(false, window, cx)),
                    ),
            )
            .child(
                IconButton::new("timeline-show", IconName::Crosshair)
                    .icon_size(IconSize::Small)
                    .disabled(none)
                    .aria_label(ui::t("Show in Repository Log"))
                    .tooltip(Tooltip::text(ui::t("Show in Repository Log")))
                    .on_click(
                        cx.listener(|panel, _, window, cx| panel.timeline_open(true, window, cx)),
                    ),
            )
            .child(
                IconButton::new("timeline-copy", IconName::Copy)
                    .icon_size(IconSize::Small)
                    .disabled(none)
                    .aria_label(ui::t("Copy SHA"))
                    .tooltip(Tooltip::text(ui::t("Copy SHA")))
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.copy_timeline_id(cx);
                    })),
            );
        v_flex()
            .size_full()
            .child(bar)
            .when(!timeline.failed.is_empty(), |view| {
                let message = format!(
                    "{} · {}/{} · {failed}",
                    ui::t("Could not load Git history"),
                    timeline.failed.len(),
                    timeline.total
                );
                view.child(
                    h_flex()
                        .id("timeline-failures")
                        .debug_selector(|| "timeline-failures".into())
                        .w_full()
                        .min_w_0()
                        .flex_none()
                        .px_2()
                        .gap_1()
                        .h_7()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new(message.clone())
                                .size(LabelSize::Small)
                                .color(Color::Warning)
                                .flex_1()
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(message))
                        .child(
                            Button::new("timeline-retry", ui::t("Retry"))
                                .label_size(LabelSize::Small)
                                .disabled(timeline.loading.is_some())
                                .on_click(
                                    cx.listener(|panel, _, _, cx| panel.reload_timeline(false, cx)),
                                ),
                        ),
                )
            })
            .child(
                uniform_list(
                    "timeline-commits",
                    count,
                    cx.processor(move |panel, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|index| panel.timeline_row(index, compact, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&timeline.scroll)
                .w_full()
                .min_h_0()
                .flex_1(),
            )
            .when(
                timeline.loading.is_some() || (count == 0 && timeline.failed.is_empty()) || more,
                |view| {
                    view.child(
                        h_flex()
                            .w_full()
                            .h_7()
                            .justify_center()
                            .gap_2()
                            .when(timeline.loading.is_some(), |row| {
                                row.child(
                                    Label::new(format!(
                                        "{} · {}/{}",
                                        if searching {
                                            ui::t("Searching…")
                                        } else {
                                            ui::t("Loading…")
                                        },
                                        timeline.total.saturating_sub(timeline.pending.len()),
                                        timeline.total
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                            })
                            .when(
                                timeline.loading.is_none()
                                    && count == 0
                                    && timeline.failed.is_empty(),
                                |row| {
                                    row.child(
                                        Label::new(ui::t("No commits match these filters"))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                },
                            )
                            .when(more && timeline.loading.is_none(), |row| {
                                row.child(
                                    Button::new("timeline-older", ui::t("Load Older Commits"))
                                        .on_click(cx.listener(|panel, _, _, cx| {
                                            panel.query_timeline(Request::Older, false, cx);
                                        })),
                                )
                            }),
                    )
                },
            )
            .into_any_element()
    }

    fn timeline_tab(&self, window: &mut Window, cx: &mut App) {
        if let Some(search) = self.timeline.search_focus(cx) {
            if search.contains_focused(window, cx) {
                self.focus_handle.focus(window, cx);
            } else {
                search.focus(window, cx);
            }
        }
    }

    fn copy_timeline_id(&self, cx: &mut App) {
        if let Some(row) = self.timeline.selected_row() {
            cx.write_to_clipboard(ClipboardItem::new_string(row.commit.sha.to_string()));
        }
    }

    pub(super) fn bind_timeline_actions(&self, view: gpui::Div, cx: &Context<Self>) -> gpui::Div {
        view.on_action(cx.listener(|panel, _: &OpenCommitView, window, cx| {
            panel.timeline_open(false, window, cx)
        }))
        .on_action(cx.listener(|panel, _: &FocusSearch, window, cx| {
            if let Some(search) = panel.timeline.search_focus(cx) {
                search.focus(window, cx)
            }
        }))
        .on_action(
            cx.listener(|panel, _: &FocusNextTabStop, window, cx| panel.timeline_tab(window, cx)),
        )
        .on_action(
            cx.listener(|panel, _: &FocusPreviousTabStop, window, cx| {
                panel.timeline_tab(window, cx)
            }),
        )
        .on_action(cx.listener(|panel, _: &CopyCommitSha, _, cx| panel.copy_timeline_id(cx)))
        .on_action(cx.listener(|panel, _: &menu::SelectNext, _, cx| panel.timeline_move(1, cx)))
        .on_action(
            cx.listener(|panel, _: &menu::SelectPrevious, _, cx| panel.timeline_move(-1, cx)),
        )
        .on_action(
            cx.listener(|panel, _: &menu::SelectFirst, _, cx| panel.timeline_move(isize::MIN, cx)),
        )
        .on_action(
            cx.listener(|panel, _: &menu::SelectLast, _, cx| panel.timeline_move(isize::MAX, cx)),
        )
        .on_action(cx.listener(|panel, _: &menu::Confirm, window, cx| {
            panel.timeline_open(false, window, cx)
        }))
        .on_action(
            cx.listener(|panel, _: &menu::SecondaryConfirm, window, cx| {
                panel.timeline_open(true, window, cx)
            }),
        )
        .on_action(cx.listener(|panel, _: &menu::Cancel, window, cx| {
            if let Some(search) = &panel.timeline.search
                && !search.read(cx).is_empty(cx)
            {
                search.update(cx, |editor, cx| editor.set_text("", window, cx));
                window.focus(&search.focus_handle(cx), cx);
            } else {
                cx.propagate();
            }
        }))
    }
}

#[cfg(feature = "test-support")]
pub mod preview {
    use super::*;

    pub fn open(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut App) -> Option<()> {
        workspace
            .read(cx)
            .panel::<GitLogPanel>(cx)?
            .update(cx, |panel, cx| {
                panel.select_tab(GitTab::Timeline, window, cx);
            });
        Some(())
    }

    pub fn older(workspace: &Entity<Workspace>, cx: &mut App) -> Option<()> {
        workspace
            .read(cx)
            .panel::<GitLogPanel>(cx)?
            .update(cx, |panel, cx| {
                panel.query_timeline(Request::Older, false, cx);
            });
        Some(())
    }

    pub fn refresh(workspace: &Entity<Workspace>, cx: &mut App) -> Option<()> {
        workspace
            .read(cx)
            .panel::<GitLogPanel>(cx)?
            .update(cx, |panel, cx| panel.reload_timeline(false, cx));
        Some(())
    }

    pub fn search_focused(workspace: &Workspace, window: &Window, cx: &App) -> bool {
        workspace
            .panel::<GitLogPanel>(cx)
            .and_then(|panel| panel.read(cx).timeline.search_focus(cx))
            .is_some_and(|focus| focus.contains_focused(window, cx))
    }

    pub fn focus_search(
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<()> {
        let panel = workspace.read(cx).panel::<GitLogPanel>(cx)?;
        panel.read(cx).timeline.search_focus(cx)?.focus(window, cx);
        Some(())
    }

    pub fn log_matches_diff(workspace: &Workspace, cx: &App) -> Option<bool> {
        let panel = workspace.panel::<GitLogPanel>(cx)?;
        let panel = panel.read(cx);
        if panel.active_tab != GitTab::Log(0) {
            return None;
        }
        let (repository, graph) = panel.graph.as_ref()?;
        let item = workspace.active_item_as::<CommitView>(cx)?;
        let diff = item.read(cx);
        let sha = graph.read(cx).selected_row_for_test()?;
        Some(repository == diff.repository() && diff.commit_sha().as_str() == sha.to_string())
    }

    pub fn selected_diff(workspace: &Workspace, cx: &App) -> Option<bool> {
        let panel = workspace.panel::<GitLogPanel>(cx)?;
        let entry = panel.read(cx).timeline.selected_row()?;
        let item = workspace.active_item_as::<CommitView>(cx)?;
        let diff = item.read(cx);
        Some(
            diff.repository().read(cx).id == entry.root
                && diff.commit_sha().as_str() == entry.commit.sha.to_string(),
        )
    }

    pub struct Results {
        pub count: usize,
        pub selected: Option<SharedString>,
        pub failed: Vec<SharedString>,
        pub more: bool,
    }

    pub fn results(workspace: &Workspace, cx: &App) -> Option<Results> {
        let panel = workspace.panel::<GitLogPanel>(cx)?;
        let panel = panel.read(cx);
        let state = &panel.timeline;
        if panel.active_tab != GitTab::Timeline || state.loading.is_some() {
            return None;
        }
        Some(Results {
            count: state.rows.len(),
            selected: state.selected_row().map(|row| row.name.clone()),
            failed: state.failed.values().cloned().collect(),
            more: !state.cursors.is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_highlights_unicode_and_overlaps_only_on_character_boundaries() {
        let timeline = Timeline {
            highlights: vec!["i".to_owned(), "快照".to_owned(), "照a".to_owned()],
            ..Default::default()
        };
        let label = timeline.label("İ 快照A".into());
        assert_eq!(label.highlight_indices(), &[0, 3, 6, 9]);
    }

    #[test]
    fn timeline_pagination_retains_the_visible_commit_when_another_root_inserts_above_it() {
        let row = |time: u8| TimelineCommit {
            sha: Oid::from_bytes(&[time; 20]).expect("commit id"),
            timestamp: i64::from(time),
            author: "Ada".into(),
            subject: "Change".into(),
        };
        let mut timeline = Timeline::default();
        let current = timeline.begin(Request::Refresh);
        timeline.publish(
            current,
            RepositoryId(1),
            "orders".into(),
            Some(TimelinePage {
                commits: vec![row(30), row(10)],
                next: None,
            }),
        );
        timeline.select(0);
        timeline
            .scroll
            .scroll_to_item_strict(1, ScrollStrategy::Top);
        let next = timeline.begin(Request::Older);
        timeline.publish(
            next,
            RepositoryId(2),
            "stock".into(),
            Some(TimelinePage {
                commits: vec![row(20)],
                next: None,
            }),
        );
        assert_eq!(timeline.selected, Some(0));
        assert_eq!(timeline.scroll.logical_scroll_top_index(), 2);
        assert_eq!(
            timeline.row(2).expect("same top commit").commit.sha,
            row(10).sha
        );
    }

    #[test]
    fn timeline_keeps_same_commit_in_distinct_roots_and_selection_after_refresh() {
        let sha = Oid::from_bytes(&[5; 20]).expect("oid");
        let entry = |id, time, name: &str| {
            Entry::new(
                RepositoryId(id),
                name.to_owned().into(),
                TimelineCommit {
                    sha,
                    timestamp: time,
                    author: "Lee".into(),
                    subject: "Change requests".into(),
                },
            )
        };
        let mut timeline = Timeline::default();
        let page = |entry: Entry| {
            Some(TimelinePage {
                commits: vec![entry.commit],
                next: None,
            })
        };
        let generation = timeline.begin(Request::Refresh);
        timeline.publish(
            generation,
            RepositoryId(1),
            "ui".into(),
            page(entry(1, 21, "ui")),
        );
        timeline.publish(
            generation,
            RepositoryId(2),
            "api".into(),
            page(entry(2, 22, "api")),
        );
        assert_eq!(timeline.rows.len(), 2);
        assert_eq!(
            timeline.selected_row().map(Entry::key),
            Some((RepositoryId(2), sha))
        );
        let next = timeline.begin(Request::Refresh);
        timeline.publish(next, RepositoryId(1), "ui".into(), page(entry(1, 24, "ui")));
        timeline.publish(
            next,
            RepositoryId(2),
            "api".into(),
            page(entry(2, 22, "api")),
        );
        assert_eq!(timeline.selected, Some(1));
        timeline.publish(generation, RepositoryId(1), "ui".into(), None);
        assert_eq!(timeline.rows.len(), 2);
        assert!(timeline.failed.is_empty());
        let current = timeline.begin(Request::Search);
        timeline.publish(current, RepositoryId(2), "api".into(), None);
        timeline.publish(
            current,
            RepositoryId(1),
            "ui".into(),
            page(entry(1, 24, "ui")),
        );
        timeline.publish(
            next,
            RepositoryId(2),
            "api".into(),
            page(entry(2, 99, "api")),
        );
        assert_eq!(timeline.rows.len(), 1);
        assert_eq!(
            timeline.selected_row().map(Entry::key),
            Some((RepositoryId(1), sha))
        );
        assert_eq!(
            timeline
                .failed
                .get(&RepositoryId(2))
                .map(SharedString::as_str),
            Some("api")
        );
        timeline.cancel();
        timeline.publish(
            current,
            RepositoryId(2),
            "api".into(),
            page(entry(2, 102, "api")),
        );
        assert!(timeline.rows.is_empty());
    }

    #[gpui::test]
    async fn timeline_search_includes_matches_after_two_pages_and_keeps_root_identity(
        cx: &mut gpui::TestAppContext,
    ) {
        use git::repository::{CommitData, InitialGraphCommitData};
        use std::{path::Path, sync::Arc, time::Duration};
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::init(cx);
            crate::init(cx);
        });
        let executor = cx.executor();
        let fs = fs::FakeFs::new(executor.clone());
        let roots = [
            Path::new(util::path!("/inventory")),
            Path::new(util::path!("/ledger")),
        ];
        let oid = |number: usize| {
            format!("{number:040x}")
                .parse::<Oid>()
                .expect("Test commit")
        };
        for root in roots {
            fs.insert_tree(root, serde_json::json!({".git": {}, "file.txt": "sample"}))
                .await;
            let git = root.join(".git");
            fs.set_branch_name(&git, Some("main"));
            fs.set_graph_commits(
                &git,
                (1..=367)
                    .map(|index| {
                        Arc::new(InitialGraphCommitData {
                            sha: oid(index),
                            parents: Default::default(),
                            ref_names: Vec::new(),
                        })
                    })
                    .collect(),
            );
            fs.set_commit_data(
                &git,
                (1..=367).map(|index| {
                    let subject = if index == 353 {
                        "Stock [v2.0] 快照"
                    } else {
                        "Ordinary update"
                    };
                    (
                        CommitData {
                            sha: oid(index),
                            parents: Default::default(),
                            author_name: "Ada Lin".into(),
                            author_email: "fixture@localhost.invalid".into(),
                            commit_timestamp: 1700000500 - index as i64,
                            subject: subject.into(),
                            message: subject.into(),
                        },
                        false,
                    )
                }),
            );
        }
        let project = project::Project::test(fs.clone(), roots, cx).await;
        cx.run_until_parked();
        let (multi, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        let panel = workspace.read_with(&*cx, |workspace, cx| {
            workspace.panel::<GitLogPanel>(cx).expect("Log panel")
        });
        cx.update(|window, cx| open(&workspace.downgrade(), None, window, cx));
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            panel.select_tab(GitTab::Timeline, window, cx)
        });
        cx.run_until_parked();
        let search = panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 300);
            assert!(!panel.timeline.cursors.is_empty());
            panel.timeline.search.clone().expect("Timeline search")
        });
        let query = |value: &str, cx: &mut gpui::VisualTestContext| {
            search.update_in(cx, |editor, window, cx| editor.set_text(value, window, cx));
            cx.run_until_parked();
            executor.advance_clock(Duration::from_millis(300));
            cx.run_until_parked();
        };
        query("ADA   [V2.0] 快照", cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 2, "Missing older matches");
            let first = panel.timeline.row(0).expect("First owner's match");
            let second = panel.timeline.row(1).expect("Second owner's match");
            assert_eq!(first.commit.sha, oid(353));
            assert_eq!(second.commit.sha, oid(353));
            assert_ne!(first.root, second.root);
            assert!(panel.timeline.cursors.is_empty());
        });
        query("ledger 快照 00000161", cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 1);
            let row = panel.timeline.selected_row().expect("Matching owner");
            assert_eq!(row.name.as_str(), "ledger");
            assert_eq!(row.commit.sha, oid(353));
        });
        query("nowhere", cx);
        panel.read_with(&*cx, |panel, _| {
            assert!(panel.timeline.selected_row().is_none());
            assert!(panel.timeline.cursors.is_empty() && panel.timeline.failed.is_empty());
        });

        query("ordinary", cx);
        for expected in [600, 732] {
            panel.update(cx, |panel, cx| {
                panel.query_timeline(Request::Older, false, cx)
            });
            cx.run_until_parked();
            panel.read_with(&*cx, |panel, _| {
                let timeline = &panel.timeline;
                assert_eq!(timeline.rows.len(), expected);
                assert_eq!(
                    timeline
                        .rows
                        .iter()
                        .map(Entry::key)
                        .collect::<HashSet<_>>()
                        .len(),
                    expected
                );
                assert_eq!(timeline.cursors.is_empty(), expected == 732);
            });
        }

        let active = project.read_with(&*cx, |project, cx| {
            project.active_repository(cx).expect("Active root")
        });
        active.update(cx, |repository, cx| {
            repository.graph_data(LogSource::All, LogOrder::DateOrder, 0..usize::MAX, cx);
        });
        cx.run_until_parked();
        let (git, id) = active.read_with(&*cx, |repo, _| {
            assert!(
                repo.get_graph_data(LogSource::All, LogOrder::DateOrder)
                    .is_some_and(|graph| graph.commit_oid_to_index.contains_key(&oid(353)))
            );
            (repo.dot_git_abs_path.to_path_buf(), repo.id)
        });
        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(&git, false, |state| {
            state.next_timeline = Some(gate.clone())
        })
        .expect("Delay full history only");
        panel.update(cx, |panel, _| panel.timeline.session = Default::default());
        query(&oid(353).to_string(), cx);
        assert_eq!(gate.waiting(), 1);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.pending.get(&id), Some(&Some(oid(353))));
            assert!(
                panel
                    .timeline
                    .rows
                    .iter()
                    .any(|row| row.key() == (id, oid(353)))
            );
        });
        gate.open();
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert!(panel.timeline.pending.is_empty());
            assert_eq!(panel.timeline.rows.len(), 2);
        });

        // Removing the last tag outside the IDE leaves the object and the old
        // single-root graph intact. Neither a warm page nor a direct hash
        // preview may resurrect the commit before the new traversal finishes.
        let previous = fs
            .with_git_state(&git, false, |state| {
                let previous = state.graph_commits.clone();
                state.graph_commits.retain(|entry| entry.sha != oid(353));
                previous
            })
            .expect("Drop only tag without an IDE event");
        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(&git, false, |state| {
            state.next_timeline = Some(gate.clone())
        })
        .expect("Delay history after external tag removal");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        assert_eq!(gate.waiting(), 1);
        panel.read_with(&*cx, |panel, _| {
            assert!(
                panel.timeline.rows.iter().all(|row| row.root != id),
                "A stale graph promoted an unreachable commit"
            );
        });
        gate.open();
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 1);
            assert!(panel.timeline.failed.is_empty());
            assert!(panel.timeline.rows.iter().all(|row| row.root != id));
        });
        fs.with_git_state(&git, false, |state| state.graph_commits = previous)
            .expect("Restore tag without notifying the panel");
        query("快照", cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 2, "A warm index hid a new ref");
        });
        let previous = fs
            .with_git_state(&git, true, |state| {
                let previous = state.graph_commits.clone();
                state.graph_commits.retain(|entry| entry.sha != oid(353));
                previous
            })
            .expect("External ref change while the timeline is idle");
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..5 {
                cx.run_until_parked();
                executor.advance_clock(Duration::from_millis(300));
            }
            cx.run_until_parked();
        };
        settle(cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(
                panel.timeline.rows.len(),
                1,
                "Stale result on an idle timeline"
            );
            assert!(panel.timeline.rows.iter().all(|row| row.root != id));
        });
        fs.with_git_state(&git, true, |state| state.graph_commits = previous)
            .expect("Restore tag in the background");
        settle(cx);
        panel.read_with(&*cx, |panel, _| assert_eq!(panel.timeline.rows.len(), 2));

        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(&git, false, |state| {
            state.next_timeline = Some(gate.clone())
        })
        .expect("Pause traversal after reading old references");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        assert_eq!(gate.waiting(), 1);
        let previous = fs
            .with_git_state(&git, true, |state| {
                let previous = state.graph_commits.clone();
                state.graph_commits.retain(|entry| entry.sha != oid(353));
                previous
            })
            .expect("Drop tag before the old traversal delivers a match");
        settle(cx);
        assert_eq!(
            gate.waiting(),
            0,
            "Old history blocked its own invalidation"
        );
        gate.open();
        settle(cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 1);
            assert!(panel.timeline.rows.iter().all(|row| row.root != id));
        });
        fs.with_git_state(&git, true, |state| state.graph_commits = previous)
            .expect("Restore tag after cancellation");
        settle(cx);
        query("ordinary", cx);
        panel.update(cx, |panel, cx| {
            panel.query_timeline(Request::Older, false, cx)
        });
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            panel.query_timeline(Request::Older, false, cx)
        });
        cx.run_until_parked();

        let ledger = roots[1].join(".git");
        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(&ledger, false, |state| {
            state.next_timeline = Some(gate.clone())
        })
        .expect("Delay ledger");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        assert_eq!(gate.waiting(), 1);
        panel.read_with(&*cx, |panel, _| {
            assert!(panel.timeline.loading.is_some());
            assert_eq!(panel.timeline.rows.len(), 366);
            assert!(
                panel
                    .timeline
                    .rows
                    .iter()
                    .all(|row| row.name == "inventory")
            );
        });
        query("ledger 快照", cx);
        assert_eq!(
            gate.waiting(),
            0,
            "Old Git stream must be dropped by a new query"
        );
        gate.open();
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 1);
            assert_eq!(
                panel.timeline.selected_row().expect("fresh query").key().1,
                oid(353)
            );
        });

        fs.with_git_state(&ledger, false, |state| {
            state.simulated_graph_error = Some("unavailable".into())
        })
        .expect("Fail ledger");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        query("快照", cx);
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(
                panel
                    .timeline
                    .failed
                    .values()
                    .map(SharedString::as_str)
                    .collect::<Vec<_>>(),
                ["ledger"]
            );
            assert_eq!(panel.timeline.rows.len(), 1);
            assert_eq!(
                panel
                    .timeline
                    .selected_row()
                    .expect("other root")
                    .name
                    .as_str(),
                "inventory"
            );
        });
        fs.with_git_state(&ledger, false, |state| state.simulated_graph_error = None)
            .expect("Recover ledger");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.timeline.rows.len(), 2);
            assert!(panel.timeline.failed.is_empty());
        });
        let gate = fs::FakeBlobReadGate::default();
        fs.with_git_state(&ledger, false, |state| {
            state.next_timeline = Some(gate.clone())
        })
        .expect("Delay before leaving");
        panel.update(cx, |panel, cx| panel.reload_timeline(false, cx));
        cx.run_until_parked();
        assert_eq!(gate.waiting(), 1);
        panel.update_in(cx, |panel, window, cx| {
            panel.select_tab(GitTab::Log(0), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(gate.waiting(), 0);
        assert!(panel.read_with(&*cx, |panel, _| panel.timeline.loading.is_none()));
    }
}
