mod path_picker;

use super::date_picker::DatePicker;
use super::*;
use collections::HashSet;
use git::repository::{LogAuthor, LogFilterIndex, LogFilterQuery};
use path_picker::PathPicker;
use project::git_store::RepositoryState;
use time::Date;
use ui::PopoverMenu;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AuthorFilter {
    Identity(LogAuthor),
    Me(SharedString),
}

impl AuthorFilter {
    fn matches(&self, author: &LogAuthor) -> bool {
        match self {
            Self::Identity(identity) => identity == author,
            Self::Me(email) => email.eq_ignore_ascii_case(&author.email),
        }
    }

    fn name(&self) -> SharedString {
        match self {
            Self::Identity(author) if author.name.is_empty() => author.email.clone(),
            Self::Identity(author) => author.name.clone(),
            Self::Me(_) => ui::t("Me").into(),
        }
    }

    fn email(&self) -> SharedString {
        match self {
            Self::Identity(author) => author.email.clone(),
            Self::Me(email) => email.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct LogFilters {
    tags: Vec<SharedString>,
    pub(super) index: Option<LogFilterIndex>,
    unfiltered_index: Option<LogFilterIndex>,
    query: LogFilterQuery,
    generation: u64,
    start: Option<Date>,
    end: Option<Date>,
    pub(super) author: Option<AuthorFilter>,
    pub(super) loading: Option<Task<()>>,
    pub(super) failed: bool,
    pub(super) source_count: usize,
    pub(super) rows: HashMap<Oid, usize>,
    matching: HashSet<Oid>,
}

impl LogFilters {
    pub(super) fn includes(&self, sha: &Oid) -> bool {
        !self.active() || self.matching.contains(sha)
    }

    pub(super) fn active(&self) -> bool {
        !self.query.is_empty()
            || self.author.is_some()
            || self.start.is_some()
            || self.end.is_some()
    }

    pub(super) fn regex_active(&self) -> bool {
        self.query.regex && !self.query.text.is_empty()
    }

    fn cancel_loading(&mut self) {
        self.generation += 1;
        self.loading = None;
        self.failed = false;
    }

    fn set_query(&mut self, query: LogFilterQuery) {
        self.cancel_loading();
        // Author and date changes only need an in-memory intersection. Keep their complete
        // index around when temporarily narrowing the history with a Git query.
        if self.query.is_empty() {
            self.unfiltered_index = self.index.take();
        }
        self.index = if query.is_empty() {
            self.unfiltered_index.take()
        } else {
            None
        };
        self.query = query;
    }

    fn finish_loading(&mut self, generation: u64, index: Option<LogFilterIndex>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.loading = None;
        self.failed = index.is_none();
        self.index = index;
        self.update_matches();
        true
    }

    fn update_matches(&mut self) {
        self.matching.clear();
        if !self.active() {
            return;
        }
        let Some(index) = &self.index else { return };
        let start = self.start.map(local_midnight);
        let end = self.end.and_then(Date::next_day).map(local_midnight);
        self.matching.extend(
            index
                .commits
                .iter()
                .filter(|(author, _)| {
                    self.author
                        .as_ref()
                        .is_none_or(|filter| filter.matches(author))
                })
                .flat_map(|(_, commits)| commits)
                .filter_map(|&(sha, timestamp)| {
                    (start.is_none_or(|from| timestamp >= from)
                        && end.is_none_or(|until| timestamp < until))
                    .then_some(sha)
                }),
        );
    }

    pub(super) fn add_commits(
        &mut self,
        graph: &mut GraphData,
        commits: &[Arc<InitialGraphCommitData>],
    ) {
        self.source_count += commits.len();
        if !self.active() {
            graph.add_commits(commits);
            return;
        }
        let mut visible = Vec::new();
        for commit in commits {
            if !self.includes(&commit.sha) {
                continue;
            }
            self.rows
                .insert(commit.sha, graph.commits.len() + visible.len());
            visible.push(commit.clone());
        }
        // Connecting across an omitted commit would imply a parent relationship that does not exist.
        graph.add_commits_matching(&visible, |parent| self.includes(parent));
    }
}

fn local_midnight(date: Date) -> i64 {
    let midnight = date.midnight();
    let estimated = midnight.assume_utc();
    let offset = UtcOffset::local_offset_at(estimated).unwrap_or(UtcOffset::UTC);
    // Resolve each midnight independently so a daylight-saving change does not shift the end.
    let offset = UtcOffset::local_offset_at(midnight.assume_offset(offset)).unwrap_or(offset);
    midnight.assume_offset(offset).unix_timestamp()
}

impl GitGraph {
    pub(crate) fn set_log_tags(&mut self, tags: &[SharedString]) {
        self.filters.tags = tags.to_vec();
    }

    pub(super) fn set_log_text_filter(
        &mut self,
        query: SharedString,
        case_sensitive: bool,
        regex: bool,
        cx: &mut Context<Self>,
    ) {
        self.set_log_filter_query(
            LogFilterQuery {
                case_sensitive: !query.is_empty() && case_sensitive,
                regex: !query.is_empty() && regex,
                text: query,
                ..self.filters.query.clone()
            },
            cx,
        );
    }

    fn set_log_filter_query(&mut self, query: LogFilterQuery, cx: &mut Context<Self>) {
        if self.filters.query == query && !self.filters.failed {
            return;
        }
        self.filters.set_query(query);
        self.apply_metadata_filters(cx);
    }

    pub(super) fn set_author_filter(
        &mut self,
        author: Option<AuthorFilter>,
        cx: &mut Context<Self>,
    ) {
        if self.filters.author == author {
            return;
        }
        self.filters.author = author;
        self.apply_metadata_filters(cx);
    }

    pub(super) fn set_date_range(
        &mut self,
        start: Option<Date>,
        end: Option<Date>,
        cx: &mut Context<Self>,
    ) {
        if (self.filters.start, self.filters.end) == (start, end) {
            return;
        }
        self.filters.start = start;
        self.filters.end = end;
        self.apply_metadata_filters(cx);
    }

    pub(super) fn clear_metadata_filters(&mut self, cx: &mut Context<Self>) {
        if self.filters.active() {
            self.filters.start = None;
            self.filters.end = None;
            self.filters.author = None;
            self.filters.set_query(LogFilterQuery::default());
            self.apply_metadata_filters(cx);
        }
    }

    fn apply_metadata_filters(&mut self, cx: &mut Context<Self>) {
        if !self.filters.active() {
            self.filters.cancel_loading();
        } else if self.filters.index.is_none() {
            self.load_filter_index(cx);
        }
        self.filters.update_matches();
        self.reset_log_selection(cx);
    }

    pub(super) fn refresh_log_filters(&mut self, cx: &mut Context<Self>) {
        let reload = self.filters.active() || self.filters.loading.is_some();
        self.filters.cancel_loading();
        self.filters.index = None;
        self.filters.unfiltered_index = None;
        self.filters.matching.clear();
        if reload {
            self.load_filter_index(cx);
        }
        self.invalidate_state(cx);
    }

    fn load_filter_index(&mut self, cx: &mut Context<Self>) {
        if self.filters.loading.is_some() || self.filters.index.is_some() {
            return;
        }
        let Some(repository) = self.get_repository(cx) else {
            self.filters.failed = true;
            return;
        };
        let query = self.filters.query.clone();
        let generation = self.filters.generation;
        let result = repository.update(cx, |repo, _| {
            repo.send_job("log_filter_index", None, move |state, _| async move {
                let RepositoryState::Local(local) = state else {
                    anyhow::bail!("requires a local repository");
                };
                if query.is_empty() {
                    local.backend.log_filter_index().await
                } else {
                    local.backend.query_log_filter_index(query).await
                }
            })
        });
        self.filters.failed = false;
        self.filters.loading = Some(cx.spawn(async move |this, cx| {
            let index = match result.await {
                Ok(Ok(index)) => Some(index),
                Ok(Err(_)) | Err(_) => None,
            };
            this.update(cx, |this, cx| {
                if !this.filters.finish_loading(generation, index) {
                    return;
                }
                if this.filters.active() {
                    this.invalidate_state(cx);
                    this.commit_count_and_loading_state(cx);
                    if let Some(sha) = this.pending_select_sha
                        && let Some(index) = this.filters.rows.get(&sha).copied()
                    {
                        this.select_entry(index, ScrollStrategy::Nearest, cx);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reference,
    Author,
}

#[derive(Clone, PartialEq, Eq)]
enum Choice {
    Reference(LogSource),
    Author(Option<AuthorFilter>),
}

struct OptionRow {
    value: Choice,
    label: SharedString,
    detail: SharedString,
    icon: IconName,
    search: String,
}

fn short_reference(reference: &str) -> &str {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
        .or_else(|| reference.strip_prefix("refs/tags/"))
        .unwrap_or(reference)
}

impl OptionRow {
    fn new(value: Choice) -> Self {
        let (label, detail, icon): (SharedString, SharedString, _) = match &value {
            Choice::Author(None) => (ui::t("All Authors").into(), "".into(), IconName::Person),
            Choice::Author(Some(author)) => (author.name(), author.email(), IconName::Person),
            Choice::Reference(LogSource::Branch(reference)) => {
                let (detail, icon) = if reference.starts_with("refs/remotes/") {
                    (ui::t("Remotes"), IconName::Server)
                } else if reference.starts_with("refs/tags/") {
                    (ui::t("Tags"), IconName::Bookmark)
                } else if reference.as_str() == "HEAD" {
                    (ui::t("Current Branch"), IconName::GitCommit)
                } else {
                    (ui::t("Local"), IconName::GitBranch)
                };
                (
                    short_reference(reference).to_owned().into(),
                    detail.into(),
                    icon,
                )
            }
            Choice::Reference(_) => (ui::t("All Branches").into(), "".into(), IconName::GitGraph),
        };
        let search = format!("{label} {detail}").to_lowercase();
        Self {
            value,
            label,
            detail,
            icon,
            search,
        }
    }
}

struct LogFilterPicker {
    graph: WeakEntity<GitGraph>,
    kind: Kind,
    current: Choice,
    rows: Vec<OptionRow>,
    matches: Vec<usize>,
    selected: usize,
    empty: SharedString,
}

impl LogFilterPicker {
    fn author_rows(graph: &GitGraph) -> Vec<OptionRow> {
        let Some(authors) = graph
            .filters
            .unfiltered_index
            .as_ref()
            .or(graph.filters.index.as_ref())
        else {
            return if graph.filters.author.is_some() && graph.filters.loading.is_none() {
                vec![OptionRow::new(Choice::Author(None))]
            } else {
                Vec::new()
            };
        };
        let mut rows = vec![OptionRow::new(Choice::Author(None))];
        if let Some(email) = &authors.email
            && !email.is_empty()
        {
            rows.push(OptionRow::new(Choice::Author(Some(AuthorFilter::Me(
                email.clone(),
            )))));
        }
        let mut identities = authors.commits.keys().cloned().collect::<Vec<_>>();
        identities.sort_unstable_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.email.cmp(&right.email))
        });
        rows.extend(
            identities
                .into_iter()
                .map(|author| OptionRow::new(Choice::Author(Some(AuthorFilter::Identity(author))))),
        );
        rows
    }

    fn reference_rows(graph: &GitGraph, cx: &App) -> Vec<OptionRow> {
        let mut sources = vec![LogSource::All];
        if let Some(repository) = graph.get_repository(cx) {
            let repository = repository.read(cx);
            if repository.head_commit.is_some() {
                sources.push(LogSource::Branch("HEAD".into()));
            }
            let mut names = repository
                .branch_list
                .iter()
                .map(|branch| branch.ref_name.clone())
                .collect::<Vec<_>>();
            names.extend(graph.filters.tags.iter().cloned());
            names.sort_unstable();
            names.dedup();
            sources.extend(names.into_iter().map(LogSource::Branch));
        }
        sources
            .into_iter()
            .map(|source| OptionRow::new(Choice::Reference(source)))
            .collect()
    }

    fn open(
        graph: &Entity<GitGraph>,
        kind: Kind,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Picker<Self>> {
        if kind == Kind::Author && graph.read(cx).filters.unfiltered_index.is_none() {
            graph.update(cx, |graph, cx| graph.load_filter_index(cx));
        }
        let state = graph.read(cx);
        let waiting = kind == Kind::Author && state.filters.loading.is_some();
        let (current, rows) = match kind {
            Kind::Author => (
                Choice::Author(state.filters.author.clone()),
                Self::author_rows(state),
            ),
            Kind::Reference => (
                Choice::Reference(state.log_source.clone()),
                Self::reference_rows(state, cx),
            ),
        };
        let delegate = Self {
            graph: graph.downgrade(),
            kind,
            current,
            rows,
            matches: Vec::new(),
            selected: 0,
            empty: if waiting {
                ui::t("Loading…")
            } else {
                ui::t("No matches")
            }
            .into(),
        };
        cx.new(|cx| {
            if waiting {
                cx.observe_in(
                    graph,
                    window,
                    |picker: &mut Picker<Self>, graph, window, cx| {
                        let graph = graph.read(cx);
                        if graph.filters.loading.is_some() || !picker.delegate.rows.is_empty() {
                            return;
                        }
                        picker.delegate.rows = Self::author_rows(graph);
                        picker.delegate.empty = if graph.filters.failed {
                            ui::t("Could not load authors. Reopen to retry.")
                        } else {
                            ui::t("No matches")
                        }
                        .into();
                        picker.update_matches(picker.query(cx), window, cx);
                    },
                )
                .detach();
            }
            Picker::uniform_list(delegate, window, cx)
                .popover()
                .initial_width(rems(24.))
                .max_height(rems(20.))
        })
    }

    fn filter(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        self.matches = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                if !query.is_empty()
                    && matches!(
                        row.value,
                        Choice::Author(None) | Choice::Reference(LogSource::All)
                    )
                {
                    return None;
                }
                query
                    .split_whitespace()
                    .all(|part| row.search.contains(part))
                    .then_some(index)
            })
            .collect();
        self.selected = if query.is_empty() {
            self.rows
                .iter()
                .position(|row| row.value == self.current)
                .unwrap_or_default()
        } else {
            self.matches.sort_by_cached_key(|index| {
                self.rows.get(*index).map(|row| {
                    let label = row.label.to_lowercase();
                    (label != query, !label.starts_with(&query))
                })
            });
            0
        };
    }
}

impl PickerDelegate for LogFilterPicker {
    type ListItem = ListItem;
    fn name() -> &'static str {
        "Git log filter"
    }
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        match self.kind {
            Kind::Reference => ui::t("Branches or tags…"),
            Kind::Author => ui::t("Author name or email…"),
        }
        .into()
    }
    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(self.empty.clone())
    }
    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.filter(&query);
        Task::ready(())
    }
    fn confirm(&mut self, _: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(row) = self
            .matches
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
        else {
            return;
        };
        self.graph
            .update(cx, |graph, cx| match &row.value {
                Choice::Reference(source) => graph.set_log_filter(source.clone(), cx),
                Choice::Author(author) => graph.set_author_filter(author.clone(), cx),
            })
            .log_err();
        cx.emit(DismissEvent);
    }
    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }
    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let row = self.rows.get(*self.matches.get(index)?)?;
        let current = row.value == self.current;
        let title = format!("{}  {}", row.label, row.detail);
        Some(
            ListItem::new(("log-choice", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .aria_label(title.clone())
                .start_slot(
                    Icon::new(if current { IconName::Check } else { row.icon })
                        .size(IconSize::Small)
                        .color(if current { Color::Accent } else { Color::Muted }),
                )
                .child(Label::new(row.label.clone()).truncate())
                .when(!row.detail.is_empty(), |item| {
                    item.end_slot(
                        div().max_w(rems(12.)).overflow_hidden().child(
                            Label::new(row.detail.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                })
                .tooltip(move |_, cx| Tooltip::simple(title.clone(), cx)),
        )
    }
}

fn filter_trigger<M: gpui::ManagedView>(
    menu: PopoverMenu<M>,
    id: &'static str,
    icon: IconName,
    label: String,
    tooltip: String,
    active: bool,
    compact: bool,
) -> PopoverMenu<M> {
    let color = if active { Color::Accent } else { Color::Muted };
    if compact {
        menu.trigger_with_tooltip(
            IconButton::new((id, 0usize), icon)
                .width(px(23.))
                .icon_size(IconSize::Small)
                .icon_color(color)
                .aria_label(tooltip.clone()),
            move |_, cx| Tooltip::simple(tooltip.clone(), cx),
        )
    } else {
        menu.trigger_with_tooltip(
            Button::new((id, 0usize), label)
                .label_size(LabelSize::Small)
                .aria_label(tooltip.clone())
                .color(if active {
                    Color::Accent
                } else {
                    Color::Default
                })
                .when_else(
                    active,
                    |button| button.width(px(94.)).truncate(true),
                    |button| button.start_icon(Icon::new(icon).size(IconSize::Small).color(color)),
                )
                .end_icon(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .color(color),
                ),
            move |_, cx| Tooltip::simple(tooltip.clone(), cx),
        )
    }
}

impl GitGraph {
    pub(super) fn render_log_filters(
        &self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut filters = h_flex()
            .debug_selector(|| "git-log-filter-controls".into())
            .gap_0p5()
            .flex_shrink_0();
        for kind in [Kind::Reference, Kind::Author] {
            if kind == Kind::Author && !self.git_store.read(cx).is_local() {
                continue;
            }
            let (id, label, icon, value, detail) = match kind {
                Kind::Reference => {
                    let reference = match &self.log_source {
                        LogSource::Branch(name) => Some(name.clone()),
                        _ => None,
                    };
                    (
                        "log-branch",
                        ui::t("Branch"),
                        IconName::GitBranch,
                        reference
                            .as_ref()
                            .map(|name| SharedString::from(short_reference(name).to_owned())),
                        reference,
                    )
                }
                Kind::Author => {
                    let selected = self.filters.author.as_ref();
                    (
                        "log-author",
                        ui::t("Author"),
                        IconName::Person,
                        selected.map(AuthorFilter::name),
                        selected.map(AuthorFilter::email),
                    )
                }
            };
            let active = value.is_some();
            let tooltip = match (&value, detail) {
                (Some(value), Some(detail)) if kind == Kind::Author => {
                    format!("{label} · {value} <{detail}>")
                }
                (_, Some(detail)) => format!("{label} · {detail}"),
                _ => label.to_owned(),
            };
            let graph = cx.weak_entity();
            let menu = PopoverMenu::new(id)
                .anchor(Anchor::TopRight)
                .menu(move |window, cx| {
                    Some(LogFilterPicker::open(&graph.upgrade()?, kind, window, cx))
                });
            let label = value.map_or_else(
                || label.to_owned(),
                |value| util::truncate_and_trailoff(&value, 15),
            );
            let menu = filter_trigger(menu, id, icon, label, tooltip, active, compact);
            filters = filters.child(menu);
        }
        if self.git_store.read(cx).is_local() {
            filters = filters
                .child(self.render_date_filter(compact, cx))
                .child(self.render_path_filter(compact, cx))
                .child(
                    IconButton::new("log-exclude-merges", IconName::GitCommit)
                        .width(px(23.))
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Exclude Merge Commits"))
                        .tooltip(Tooltip::text(ui::t("Exclude Merge Commits")))
                        .toggle_state(self.filters.query.exclude_merges)
                        .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                        .on_click(cx.listener(|graph, _, _, cx| {
                            let mut query = graph.filters.query.clone();
                            query.exclude_merges = !query.exclude_merges;
                            graph.set_log_filter_query(query, cx);
                        })),
                );
        }
        filters
    }

    fn render_date_filter(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let start = self.filters.start;
        let end = self.filters.end;
        let active = start.is_some() || end.is_some();
        let label = match (start, end) {
            (Some(start), Some(end)) if start == end => start.to_string(),
            (Some(start), Some(end)) => format!("{start} – {end}"),
            (Some(start), None) => format!("{start} – …"),
            (None, Some(end)) => format!("… – {end}"),
            _ => ui::t("Date").to_owned(),
        };
        let graph = cx.weak_entity();
        let menu = PopoverMenu::new("log-date-filter")
            .anchor(Anchor::TopRight)
            .menu(move |_, cx| Some(cx.new(|cx| DatePicker::new(graph.clone(), start, end, cx))));
        let tooltip = if active {
            format!("{} · {label}", ui::t("Date"))
        } else {
            ui::t("Filter by Date").to_string()
        };
        let label = match (start, end) {
            (Some(start), Some(end)) if start != end && start.year() == end.year() => {
                format!("{} – {:02}-{:02}", start, end.month() as u8, end.day())
            }
            _ => label,
        };
        filter_trigger(
            menu,
            "log-date-filter",
            IconName::Clock,
            label,
            tooltip,
            active,
            compact,
        )
    }

    fn render_path_filter(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let paths = &self.filters.query.paths;
        let label = match paths.as_slice() {
            [] => ui::t("Path").to_owned(),
            [path] => path.file_name().unwrap_or(path.as_unix_str()).to_owned(),
            _ => format!("{} ({})", ui::t("Paths"), paths.len()),
        };
        let tooltip = if paths.is_empty() {
            ui::t("Path").to_owned()
        } else {
            format!(
                "{} · {}",
                ui::t("Paths"),
                paths
                    .iter()
                    .map(|path| path.as_unix_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let graph = cx.weak_entity();
        let menu = PopoverMenu::new("log-path-filter")
            .anchor(Anchor::TopRight)
            .menu(move |window, cx| PathPicker::open(&graph.upgrade()?, window, cx));
        filter_trigger(
            menu,
            "log-path-filter",
            IconName::Folder,
            label,
            tooltip,
            !paths.is_empty(),
            compact,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn log_filters_keep_long_values_within_the_toolbar(cx: &mut gpui::TestAppContext) {
        use crate::git_graph::tests::{init_test, open_git_graph_with_history};
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let sha = Oid::from_bytes(&[1; 20]).expect("oid");
        let (_project, graph, cx) = open_git_graph_with_history(&fs, &[sha], cx).await;
        graph.update(cx, |graph, _| {
            graph.in_log_panel = true;
            graph.log_source = LogSource::Branch("refs/heads/feature/long-feature-name".into());
            graph.filters.author = Some(AuthorFilter::Identity(LogAuthor {
                name: "A long author name".into(),
                email: "author@example.test".into(),
            }));
            graph
                .filters
                .query
                .paths
                .push(RepoPath::new("src/a long file name.rs").expect("path"));
            graph.filters.start = Some(time::macros::date!(2025 - 12 - 01));
            graph.filters.end = Some(time::macros::date!(2026 - 12 - 01));
        });
        for (width, max_width) in [(360., 130.), (1400., 410.)] {
            graph.update(cx, |graph, cx| graph.set_log_panel_width(px(width), cx));
            cx.draw(
                point(px(0.), px(0.)),
                gpui::size(px(width), px(300.)),
                |_, _| graph.clone().into_any_element(),
            );
            let controls = cx
                .debug_bounds("git-log-filter-controls")
                .expect("log filters");
            assert!(
                controls.size.width <= px(max_width),
                "{width}: {controls:?}"
            );
        }
    }

    #[test]
    fn changing_log_queries_discards_stale_results_and_restores_the_author_cache() {
        let mut filters = LogFilters {
            index: Some(LogFilterIndex {
                email: Some("me@example.test".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let query = LogFilterQuery {
            paths: vec![RepoPath::new("src").expect("path")],
            text: "fix.*".into(),
            regex: true,
            ..Default::default()
        };
        filters.set_query(query.clone());
        assert!(filters.index.is_none());
        assert!(filters.active() && filters.regex_active());
        let previous = filters.generation;
        filters.set_query(LogFilterQuery {
            exclude_merges: true,
            ..query
        });
        assert!(!filters.finish_loading(previous, Some(LogFilterIndex::default())));
        assert!(filters.index.is_none());
        assert!(filters.finish_loading(filters.generation, None));
        assert!(filters.failed);
        filters.set_query(LogFilterQuery::default());
        assert!(!filters.active() && !filters.failed);
        assert_eq!(
            filters
                .index
                .as_ref()
                .and_then(|index| index.email.as_deref()),
            Some("me@example.test")
        );
    }

    fn picker(rows: Vec<Choice>, kind: Kind) -> LogFilterPicker {
        LogFilterPicker {
            graph: WeakEntity::new_invalid(),
            kind,
            current: Choice::Reference(LogSource::All),
            rows: rows.into_iter().map(OptionRow::new).collect(),
            matches: Vec::new(),
            selected: 0,
            empty: SharedString::default(),
        }
    }

    #[test]
    fn date_range_covers_both_local_days_and_intersects_authors() {
        let dates = [
            time::macros::date!(2026 - 11 - 30),
            time::macros::date!(2026 - 12 - 01),
        ];
        let [first, last] = dates;
        let start = local_midnight(first);
        let after = local_midnight(time::macros::date!(2026 - 12 - 02));
        let [before, midnight, night, next, other] =
            [1, 2, 3, 4, 5].map(|byte| Oid::from_bytes(&[byte; 20]).expect("oid"));
        let author = LogAuthor {
            name: "Lee".into(),
            email: "lee@example.test".into(),
        };
        let mut index = LogFilterIndex::default();
        index.commits.insert(
            author.clone(),
            vec![
                (before, start - 1),
                (midnight, start),
                (night, after - 1),
                (next, after),
            ],
        );
        index.commits.insert(
            LogAuthor {
                name: "Mia".into(),
                email: "mia@example.test".into(),
            },
            vec![(other, start)],
        );
        let mut filters = LogFilters {
            start: Some(first),
            end: Some(last),
            index: Some(index),
            ..Default::default()
        };
        filters.update_matches();
        assert!(
            filters.includes(&midnight) && filters.includes(&night) && filters.includes(&other)
        );
        assert!(!filters.includes(&before) && !filters.includes(&next));
        filters.author = Some(AuthorFilter::Identity(author));
        filters.end = None;
        filters.update_matches();
        assert!(filters.includes(&next) && !filters.includes(&other) && !filters.includes(&before));
        filters.end = Some(first);
        filters.start = None;
        filters.update_matches();
        assert!(
            filters.includes(&before) && filters.includes(&midnight) && !filters.includes(&night)
        );
    }

    #[test]
    fn filter_preserves_reference_namespaces_and_ranks_exact_matches() {
        let mut picker = picker(
            vec![
                Choice::Reference(LogSource::All),
                Choice::Reference(LogSource::Branch("refs/remotes/origin/release".into())),
                Choice::Reference(LogSource::Branch("refs/heads/release".into())),
                Choice::Reference(LogSource::Branch("refs/tags/release".into())),
            ],
            Kind::Reference,
        );
        picker.filter("ReLeASe");
        assert_eq!(picker.matches, vec![2, 3, 1]);
        picker.filter("origin/release");
        assert_eq!(picker.matches, vec![1]);
        picker.filter("missing");
        assert!(picker.matches.is_empty());
        picker.filter("");
        assert_eq!(picker.matches.len(), 4);
    }

    #[test]
    fn author_filter_matches_name_and_email_and_me_includes_aliases() {
        let author = LogAuthor {
            name: "Chen 林".into(),
            email: "first@example.test".into(),
        };
        let other = LogAuthor {
            email: "second@example.test".into(),
            ..author.clone()
        };
        let alias = LogAuthor {
            name: "L".into(),
            ..author.clone()
        };
        let me = AuthorFilter::Me("FIRST@example.test".into());
        assert!(me.matches(&author) && me.matches(&alias) && !me.matches(&other));
        let mut picker = picker(
            vec![
                Choice::Author(None),
                Choice::Author(Some(AuthorFilter::Identity(author))),
                Choice::Author(Some(AuthorFilter::Identity(other))),
            ],
            Kind::Author,
        );
        picker.filter("林");
        assert_eq!(picker.matches, vec![1, 2]);
        picker.filter("CHEN second@");
        assert_eq!(picker.matches, vec![2]);
    }
}
