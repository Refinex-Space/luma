use super::*;
use crate::{commit_view::CommitView, git_timestamp::format_git_date};
use futures::future::join_all;
use git::repository::TimelineCommit;
use gpui::{ClickEvent, ClipboardItem};
use project::git_store::RepositoryState;
use settings::GitDateStyle;
use time::OffsetDateTime;
use util::ResultExt as _;

const PAGE: usize = 150;

struct Entry {
    root: RepositoryId,
    name: SharedString,
    commit: TimelineCommit,
    searchable: String,
}

impl Entry {
    fn new(root: RepositoryId, name: SharedString, commit: TimelineCommit) -> Self {
        let searchable = format!(
            "{}\n{}\n{}\n{}",
            name, commit.author, commit.subject, commit.sha
        )
        .to_lowercase();
        Self {
            root,
            name,
            commit,
            searchable,
        }
    }

    fn key(&self) -> (RepositoryId, Oid) {
        (self.root, self.commit.sha)
    }
}

#[derive(Default)]
pub(super) struct Timeline {
    search: Option<Entity<Editor>>,
    scroll: UniformListScrollHandle,
    rows: Vec<Entry>,
    visible: Vec<usize>,
    selected: Option<usize>,
    per_repository: usize,
    more: bool,
    failed: Vec<SharedString>,
    loading: Option<Task<()>>,
}

impl Timeline {
    fn selected_row(&self) -> Option<&Entry> {
        self.selected.and_then(|index| self.row(index))
    }

    fn row(&self, index: usize) -> Option<&Entry> {
        self.rows.get(*self.visible.get(index)?)
    }

    pub(super) fn cancel(&mut self) {
        self.loading = None;
    }

    fn filter(&mut self, query: &str, selected: Option<(RepositoryId, Oid)>) {
        let search = query.to_lowercase();
        let terms = search.split_whitespace().collect::<Vec<_>>();
        self.visible = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, entry)| terms.iter().all(|term| entry.searchable.contains(term)))
            .map(|(i, _)| i)
            .collect();
        self.selected = selected
            .and_then(|target| {
                self.visible
                    .iter()
                    .position(|&i| self.rows.get(i).is_some_and(|entry| entry.key() == target))
            })
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.scroll
            .scroll_to_item(self.selected.unwrap_or_default(), ScrollStrategy::Nearest);
    }

    fn replace(&mut self, mut rows: Vec<Entry>, query: &str) {
        // The same object can appear in two roots, including linked worktrees.
        let selected = self.selected_row().map(Entry::key);
        rows.sort_unstable_by(|a, b| {
            b.commit
                .timestamp
                .cmp(&a.commit.timestamp)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| {
                    a.root
                        .cmp(&b.root)
                        .then_with(|| a.commit.sha.as_bytes().cmp(b.commit.sha.as_bytes()))
                })
        });
        self.rows = rows;
        self.filter(query, selected);
    }
}

impl GitLogPanel {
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
            cx.subscribe(&search, |this, search, event, cx| {
                if let EditorEvent::BufferEdited = event {
                    this.timeline.filter(&search.read(cx).text(cx), None);
                    this.timeline.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            })
            .detach();
            self.timeline.search = Some(search);
        }
        self.reload_timeline(false, cx);
    }

    pub(super) fn reload_timeline(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.timeline.per_repository = self.timeline.per_repository.max(PAGE);
        let limit = self.timeline.per_repository;
        let store = self.git_store.read(cx);
        let names = store.display_names(cx);
        let roots = store
            .repositories()
            .iter()
            .map(|(&id, repo)| {
                (
                    id,
                    names
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| repo.read(cx).display_name()),
                    repo.clone(),
                )
            })
            .collect::<Vec<_>>();
        self.timeline.loading = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(180))
                    .await;
            }
            let mut entries = Vec::new();
            let mut more = false;
            let mut failures = Vec::new();
            for batch in roots.chunks(4) {
                let requests = batch
                    .iter()
                    .map(|(_, _, repo)| {
                        repo.update(cx, |repo, _| {
                            repo.send_job("timeline", None, move |state, _| async move {
                                let RepositoryState::Local(local) = state else {
                                    anyhow::bail!("Local history required")
                                };
                                local.backend.timeline(limit.saturating_add(1)).await
                            })
                        })
                    })
                    .collect::<Vec<_>>();
                for ((id, name, _), response) in batch.iter().zip(join_all(requests).await) {
                    match response {
                        Ok(Ok(commits)) => {
                            more |= commits.len() > limit;
                            entries.extend(
                                commits
                                    .into_iter()
                                    .take(limit)
                                    .map(|commit| Entry::new(*id, name.clone(), commit)),
                            );
                        }
                        _ => failures.push(name.clone()),
                    }
                }
            }
            this.update(cx, |panel, cx| {
                let state = &mut panel.timeline;
                let query = state
                    .search
                    .as_ref()
                    .map(|search| search.read(cx).text(cx))
                    .unwrap_or_default();
                state.loading = None;
                state.more = more;
                state.failed = failures;
                state.replace(entries, &query);
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn timeline_move(&mut self, direction: isize, cx: &mut Context<Self>) {
        let Some(end) = self.timeline.visible.len().checked_sub(1) else {
            return;
        };
        let index = self
            .timeline
            .selected
            .unwrap_or_default()
            .saturating_add_signed(direction)
            .min(end);
        self.timeline.selected = Some(index);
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
                .debug_selector(move || format!("timeline-row-{index}"))
                .h(rems(1.72))
                .w_full()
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
                        .child(
                            Label::new(entry.name.clone())
                                .size(LabelSize::Small)
                                .truncate_start(),
                        ),
                )
                .child(
                    div().flex_1().min_w_0().overflow_hidden().child(
                        Label::new(entry.commit.subject.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    ),
                )
                .when(!compact, |row| {
                    row.child(
                        div().w(rems(7.)).overflow_hidden().child(
                            Label::new(entry.commit.author.clone())
                                .size(LabelSize::Small)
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
                    Label::new(entry.commit.sha.display_short())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .buffer_font(cx),
                )
                .tooltip(move |_, cx| Tooltip::simple(title.clone(), cx))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.timeline.selected = Some(index);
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
        let count = timeline.visible.len();
        let compact = width < px(740.);
        let none = timeline.selected_row().is_none();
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
                    .children(timeline.search.iter().cloned()),
            )
            .child(
                Label::new(count.to_string())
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
                        if let Some(row) = panel.timeline.selected_row() {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                row.commit.sha.to_string(),
                            ));
                        }
                    })),
            );
        v_flex()
            .size_full()
            .child(bar)
            .when(!timeline.failed.is_empty(), |view| {
                view.child(
                    div().px_2().child(
                        Label::new(format!(
                            "{} · {}",
                            ui::t("Could not load Git history"),
                            timeline.failed.join(", ")
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Warning)
                        .truncate(),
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
                timeline.loading.is_some() || count == 0 || timeline.more,
                |view| {
                    view.child(
                        h_flex()
                            .w_full()
                            .h_7()
                            .justify_center()
                            .gap_2()
                            .when(timeline.loading.is_some(), |row| {
                                row.child(
                                    Label::new(ui::t("Loading…"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .when(timeline.loading.is_none() && count == 0, |row| {
                                row.child(
                                    Label::new(ui::t("No commits match these filters"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .when(timeline.more && timeline.loading.is_none(), |row| {
                                row.child(
                                    Button::new("timeline-older", ui::t("Load Older Commits"))
                                        .on_click(cx.listener(|panel, _, _, cx| {
                                            panel.timeline.per_repository =
                                                panel.timeline.per_repository.saturating_add(PAGE);
                                            panel.reload_timeline(false, cx);
                                        })),
                                )
                            }),
                    )
                },
            )
            .into_any_element()
    }

    pub(super) fn bind_timeline_actions(&self, view: gpui::Div, cx: &Context<Self>) -> gpui::Div {
        view.on_action(cx.listener(|panel, _: &menu::SelectNext, _, cx| panel.timeline_move(1, cx)))
            .on_action(
                cx.listener(|panel, _: &menu::SelectPrevious, _, cx| panel.timeline_move(-1, cx)),
            )
            .on_action(cx.listener(|panel, _: &menu::SelectFirst, _, cx| {
                panel.timeline_move(isize::MIN, cx)
            }))
            .on_action(
                cx.listener(|panel, _: &menu::SelectLast, _, cx| {
                    panel.timeline_move(isize::MAX, cx)
                }),
            )
            .on_action(cx.listener(|panel, _: &menu::Confirm, window, cx| {
                panel.timeline_open(false, window, cx)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        timeline.replace(vec![entry(1, 21, "ui"), entry(2, 22, "api")], "");
        assert_eq!(timeline.visible.len(), 2);
        assert_eq!(
            timeline.selected_row().map(Entry::key),
            Some((RepositoryId(2), sha))
        );
        timeline.replace(vec![entry(2, 22, "api"), entry(1, 24, "ui")], "");
        assert_eq!(timeline.selected, Some(1));
        timeline.filter("UI lee req", None);
        assert_eq!(
            timeline.selected_row().map(Entry::key),
            Some((RepositoryId(1), sha))
        );
        timeline.filter("missing", None);
        assert!(timeline.selected_row().is_none());
    }
}
