mod branch_toolbar;
mod timeline;
#[cfg(feature = "test-support")]
pub use timeline::preview as timeline_preview;
mod tool_window;

use crate::{git_graph::GitGraph, git_panel_settings::GitPanelSettings};
use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent};
use git::{
    Oid,
    repository::{Branch, LogOrder, LogSource, UpstreamTrackingStatus},
};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, ScrollStrategy, Subscription, Task,
    UniformListScrollHandle, WeakEntity, actions, container_query, uniform_list,
};
use project::git_store::{
    GitGraphEvent, GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositoryId,
};
use settings::Settings;
use tool_window::GitTab;
use ui::{ListItem, Tooltip, prelude::*};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    git_log,
    [
        /// Toggles the Git Log panel.
        ToggleFocus,
    ]
);

pub(super) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<GitLogPanel>(window, cx);
    });
}

pub fn add_to_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let git_store = workspace.project().read(cx).git_store().clone();
    let panel = cx.new(|cx| {
        cx.subscribe_in(&git_store, window, GitLogPanel::on_git_event)
            .detach();
        let trees = workspace.project().read(cx).worktree_store();
        cx.subscribe(&trees, GitLogPanel::on_timeline_metadata)
            .detach();
        GitLogPanel {
            workspace: workspace.weak_handle(),
            git_store,
            focus_handle: cx.focus_handle(),
            active: false,
            graph: None,
            extra_logs: Vec::new(),
            active_tab: GitTab::Log(0),
            timeline: Default::default(),
            show_console: true,
            show_worktrees: true,
            console_timer: None,
            console_observer: None,
            console_scroll: UniformListScrollHandle::new(),
            worktree_scroll: UniformListScrollHandle::new(),
            saved_favorites: HashMap::default(),
            branch_search: None,
            branch_scroll: UniformListScrollHandle::new(),
            show_branches: None,
            branch_width_ratio: None,
            references: ReferenceTree::default(),
        }
    });
    workspace.add_panel(panel, window, cx);
}

pub(super) fn open(
    workspace: &WeakEntity<Workspace>,
    sha: Option<Oid>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let panel = workspace.update(cx, |workspace, cx| {
        workspace.reveal_panel::<GitLogPanel>(window, cx);
        workspace.focus_panel::<GitLogPanel>(window, cx)
    });
    // Showing a cached commit can synchronously read the workspace for Markdown languages.
    if let Some(panel) = panel {
        panel.update(cx, |panel, cx| {
            if !matches!(panel.active_tab, GitTab::Log(_)) {
                panel.select_tab(GitTab::Log(0), window, cx);
            }
            if let Some(sha) = sha
                && let Some(graph) = panel.active_graph()
            {
                graph.update(cx, |graph, cx| graph.reveal_log_commit(sha, window, cx));
                cx.notify();
            }
        });
    }
}

struct DraggedBranchDivider;

fn branch_width(available: Pixels, desired: Pixels) -> Pixels {
    let maximum = (available - px(320.)).max(px(144.)).min(available * 0.6);
    desired.max(px(144.)).min(maximum)
}

#[derive(Default)]
struct ReferenceTree {
    rows: Vec<ReferenceRow>,
    tags: Vec<SharedString>,
    sorted_refs: Vec<(SharedString, Option<UpstreamTrackingStatus>)>,
    current: Option<SharedString>,
    expanded: HashSet<SharedString>,
    search_collapsed: HashSet<SharedString>,
    favorites: HashSet<SharedString>,
    query: String,
}

struct ReferenceRow {
    key: SharedString,
    label: SharedString,
    depth: usize,
    kind: ReferenceKind,
}

enum ReferenceKind {
    Folder {
        expanded: bool,
    },
    Branch {
        tracking: Option<UpstreamTrackingStatus>,
    },
    Tag,
}

impl ReferenceTree {
    fn reset(&mut self) {
        *self = Self::default();
        self.expanded.insert("refs/heads".into());
    }

    fn toggle(&mut self, key: SharedString) {
        let folders = if self.query.is_empty() {
            &mut self.expanded
        } else {
            &mut self.search_collapsed
        };
        if !folders.remove(&key) {
            folders.insert(key);
        }
    }

    fn expand_all(&mut self, expand: bool) {
        let searching = !self.query.is_empty();
        let folders = if searching {
            &mut self.search_collapsed
        } else {
            &mut self.expanded
        };
        folders.clear();
        if expand != searching {
            for (reference, _) in &self.sorted_refs {
                for (offset, _) in reference.match_indices('/').skip(1) {
                    let folder = &reference[..offset];
                    if !folders.contains(folder) {
                        folders.insert(folder.to_owned().into());
                    }
                }
            }
        }
        self.rebuild();
    }

    fn reveal(&mut self, reference: &str) -> Option<usize> {
        self.query.clear();
        self.search_collapsed.clear();
        for (offset, _) in reference.match_indices('/').skip(1) {
            self.expanded.insert(reference[..offset].to_owned().into());
        }
        self.rebuild();
        self.rows.iter().position(|row| row.key == reference)
    }

    fn toggle_favorite(&mut self, reference: SharedString) {
        if !self.favorites.remove(&reference) {
            self.favorites.insert(reference);
        }
        self.sort_refs();
        self.rebuild();
    }

    fn sort_refs(&mut self) {
        if self.favorites.is_empty() {
            self.sorted_refs
                .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            return;
        }
        // Keep entire directories together when a nested favorite moves ahead of its siblings.
        fn prefixes(reference: &str) -> impl Iterator<Item = &str> {
            reference
                .match_indices('/')
                .skip(1)
                .map(|(offset, _)| &reference[..offset])
                .chain(std::iter::once(reference))
        }
        let pinned = self
            .favorites
            .iter()
            .flat_map(|reference| prefixes(reference).skip(1))
            .collect::<HashSet<_>>();
        self.sorted_refs.sort_unstable_by(|(left, _), (right, _)| {
            let rank = |prefix| (!pinned.contains(prefix), prefix);
            prefixes(left).map(rank).cmp(prefixes(right).map(rank))
        });
    }

    fn update_refs(&mut self, branches: &[Branch]) {
        let current = branches
            .iter()
            .find(|branch| branch.is_head)
            .map(|branch| branch.ref_name.clone());
        if current != self.current {
            if let Some(reference) = &current {
                for (offset, _) in reference.match_indices('/').skip(1) {
                    self.expanded.insert(reference[..offset].to_owned().into());
                }
            }
            self.current = current;
        }
        self.sorted_refs = branches
            .iter()
            .map(|branch| {
                (
                    branch.ref_name.clone(),
                    branch
                        .upstream
                        .as_ref()
                        .and_then(|upstream| upstream.tracking.status()),
                )
            })
            .chain(self.tags.iter().map(|reference| (reference.clone(), None)))
            .collect::<Vec<_>>();
        self.sort_refs();
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.rows.clear();

        // Sorted full refs keep every directory contiguous, even when local,
        // remote and tag names share the same prefix.
        let mut seen = HashSet::default();
        'reference: for (reference, tracking) in &self.sorted_refs {
            let Some((root, name)) = reference
                .strip_prefix("refs/")
                .and_then(|path| path.split_once('/'))
            else {
                continue;
            };
            let root_label = match root {
                "heads" => ui::t("Local"),
                "remotes" => ui::t("Remotes"),
                "tags" => ui::t("Tags"),
                _ => continue,
            };
            if !self.query.is_empty() && !name.to_lowercase().contains(&self.query) {
                continue;
            }
            let mut depth = 0;
            for (offset, _) in reference.match_indices('/').skip(1) {
                let prefix = &reference[..offset];
                let expanded = if self.query.is_empty() {
                    self.expanded.contains(prefix)
                } else {
                    !self.search_collapsed.contains(prefix)
                };
                if seen.insert(prefix) {
                    let label = if depth == 0 {
                        root_label
                    } else {
                        prefix.rsplit('/').next().unwrap_or(prefix)
                    };
                    self.rows.push(ReferenceRow {
                        key: prefix.to_owned().into(),
                        label: label.to_owned().into(),
                        depth,
                        kind: ReferenceKind::Folder { expanded },
                    });
                }
                if !expanded {
                    continue 'reference;
                }
                depth += 1;
            }
            self.rows.push(ReferenceRow {
                label: name.rsplit('/').next().unwrap_or(name).to_owned().into(),
                depth,
                kind: if root == "tags" {
                    ReferenceKind::Tag
                } else {
                    ReferenceKind::Branch {
                        tracking: *tracking,
                    }
                },
                key: reference.clone(),
            });
        }
    }
}

fn tracking_counts(status: UpstreamTrackingStatus) -> impl IntoElement {
    let count = |icon, number: u32, color| {
        h_flex()
            .child(Icon::new(icon).size(IconSize::XSmall).color(color))
            .child(
                Label::new(number.to_string())
                    .size(LabelSize::XSmall)
                    .color(color),
            )
    };
    h_flex()
        .gap_1()
        .when(status.ahead > 0, |row| {
            row.child(count(IconName::ArrowUp, status.ahead, Color::Success))
        })
        .when(status.behind > 0, |row| {
            row.child(count(IconName::ArrowDown, status.behind, Color::Accent))
        })
}

struct GitLogPanel {
    workspace: WeakEntity<Workspace>,
    git_store: Entity<GitStore>,
    focus_handle: FocusHandle,
    active: bool,
    graph: Option<(Entity<Repository>, Entity<GitGraph>)>,
    extra_logs: Vec<Entity<GitGraph>>,
    active_tab: GitTab,
    timeline: timeline::Timeline,
    show_console: bool,
    show_worktrees: bool,
    console_timer: Option<Task<()>>,
    console_observer: Option<Subscription>,
    console_scroll: UniformListScrollHandle,
    worktree_scroll: UniformListScrollHandle,
    saved_favorites: HashMap<RepositoryId, HashSet<SharedString>>,
    branch_search: Option<Entity<Editor>>,
    branch_scroll: UniformListScrollHandle,
    show_branches: Option<bool>,
    branch_width_ratio: Option<f32>,
    references: ReferenceTree,
}

impl GitLogPanel {
    fn active_graph(&self) -> Option<&Entity<GitGraph>> {
        match self.active_tab {
            GitTab::Log(0) => self.graph.as_ref().map(|(_, graph)| graph),
            GitTab::Log(index) => self.extra_logs.get(index - 1),
            _ => None,
        }
    }

    fn graphs(&self) -> impl Iterator<Item = &Entity<GitGraph>> {
        self.graph
            .iter()
            .map(|(_, graph)| graph)
            .chain(&self.extra_logs)
    }

    fn new_graph(
        &self,
        repository: RepositoryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<GitGraph> {
        let graph = cx.new(|cx| {
            GitGraph::new_for_log_panel(
                repository,
                self.git_store.clone(),
                self.workspace.clone(),
                window,
                cx,
            )
        });
        cx.subscribe(&graph, |_, _, event, cx| {
            if matches!(event, workspace::item::ItemEvent::Edit) {
                cx.notify();
            }
        })
        .detach();
        graph
    }

    fn on_git_event(
        &mut self,
        _: &Entity<GitStore>,
        event: &GitStoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryRemoved(_)
                | GitStoreEvent::RepositoryUpdated(
                    _,
                    RepositoryEvent::HeadChanged
                        | RepositoryEvent::BranchListChanged
                        | RepositoryEvent::TagsChanged,
                    _
                )
        ) {
            self.timeline.invalidate(event);
            if !self.has_timeline(cx) {
                self.timeline = Default::default();
                if self.active_tab == GitTab::Timeline {
                    self.select_tab(GitTab::Log(0), window, cx);
                }
            } else if self.active && self.active_tab == GitTab::Timeline {
                self.reload_timeline(true, cx);
            }
            cx.notify();
        }
        match event {
            GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::GraphEvent(
                    (LogSource::All, LogOrder::DateOrder),
                    GitGraphEvent::FullyLoaded,
                ),
                true,
            ) if self.graph.is_some() => {
                self.refresh_tags(cx);
                self.rebuild_references(cx);
            }
            GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::TagsChanged, true) => {
                self.references.tags.clear();
                for graph in self.graphs() {
                    graph.update(cx, |graph, _| graph.set_log_tags(&[]));
                    let selected_tag = matches!(graph.read(cx).log_filter(), LogSource::Branch(name) if name.starts_with("refs/tags/"));
                    if selected_tag {
                        graph.update(cx, |graph, cx| graph.set_log_filter(LogSource::All, cx));
                    }
                }
                if self.active
                    && let Some((repository, _)) = &self.graph
                {
                    repository.update(cx, |repo, cx| {
                        repo.graph_data(LogSource::All, LogOrder::DateOrder, 0..0, cx);
                    });
                }
                self.rebuild_references(cx);
            }
            GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::GitWorktreeListChanged, true)
                if self.active_tab == GitTab::Worktrees =>
            {
                cx.notify()
            }
            GitStoreEvent::RepositoryAdded
            | GitStoreEvent::RepositoryRemoved(_)
            | GitStoreEvent::ActiveRepositoryChanged(_)
            | GitStoreEvent::RepositoryUpdated(
                _,
                RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged,
                true,
            ) => self.sync_repository(window, cx),
            _ => {}
        }
    }

    fn sync_repository(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.git_store.read(cx);
        let repository = store.active_repository();
        let changed = self.graph.as_ref().map(|(repo, _)| repo) != repository.as_ref();
        let focused = changed && self.focus_handle.contains_focused(window, cx);
        if changed {
            if let Some((previous, _)) = self.graph.take()
                && !self.references.favorites.is_empty()
            {
                self.saved_favorites.insert(
                    previous.read(cx).id,
                    std::mem::take(&mut self.references.favorites),
                );
            }
            self.saved_favorites
                .retain(|id, _| store.repositories().contains_key(id));
            self.references.reset();
            self.branch_search = None;
            self.extra_logs.clear();
            if matches!(self.active_tab, GitTab::Log(_)) {
                self.active_tab = GitTab::Log(0);
            }
            self.console_timer = None;
            self.console_observer = None;
            self.console_scroll = UniformListScrollHandle::new();
            self.worktree_scroll = UniformListScrollHandle::new();
        }
        if !self.active {
            return;
        }
        if changed {
            self.branch_search = repository.as_ref().map(|_| {
                let search = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text(ui::t("Branches or tags…"), window, cx);
                    editor
                });
                cx.subscribe(&search, |this, editor, event, cx| {
                    if let EditorEvent::BufferEdited = event
                        && this.branch_search.as_ref() == Some(&editor)
                    {
                        let query = editor.read(cx).text(cx).trim().to_lowercase();
                        if query == this.references.query {
                            return;
                        }
                        this.references.query = query;
                        this.references.search_collapsed.clear();
                        this.branch_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        this.references.rebuild();
                        cx.notify();
                    }
                })
                .detach();
                search
            });
            self.branch_scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.graph = repository.map(|repo| {
                let id = repo.read(cx).id;
                self.references.favorites = self.saved_favorites.remove(&id).unwrap_or_default();
                let graph = self.new_graph(id, window, cx);
                self.console_observer = Some(cx.observe(&repo, |this, _, cx| {
                    if this.active && this.active_tab == GitTab::Console {
                        cx.notify();
                    }
                }));
                (repo, graph)
            });
            self.refresh_tags(cx);
            if focused {
                window.focus(&self.activation_focus_handle(cx), cx);
            }
        } else if let Some((repository, _)) = &self.graph {
            for graph in self.graphs() {
                let repo = repository.read(cx);
                if let LogSource::Branch(reference) = graph.read(cx).log_filter() {
                    let missing = if reference.as_ref() == "HEAD" {
                        repo.head_commit.is_none()
                    } else {
                        !reference.starts_with("refs/tags/")
                            && !repo
                                .branch_list
                                .iter()
                                .any(|branch| &branch.ref_name == reference)
                    };
                    if missing {
                        graph.update(cx, |graph, cx| graph.set_log_filter(LogSource::All, cx));
                    }
                }
            }
        }
        self.rebuild_references(cx);
    }

    fn refresh_tags(&mut self, cx: &mut App) {
        let Some((repository, _)) = &self.graph else {
            return;
        };
        if let Some(data) = repository
            .read(cx)
            .get_graph_data(LogSource::All, LogOrder::DateOrder)
        {
            self.references.tags = data
                .commit_data
                .iter()
                .filter(|commit| !commit.ref_names.is_empty())
                .flat_map(|commit| commit.tag_names())
                .map(|name| format!("refs/tags/{name}").into())
                .collect();
            for graph in self.graphs() {
                graph.update(cx, |graph, _| graph.set_log_tags(&self.references.tags));
            }
        }
    }

    fn rebuild_references(&mut self, cx: &mut Context<Self>) {
        if let Some((repository, _)) = &self.graph {
            self.references
                .update_refs(&repository.read(cx).branch_list);
        }
        cx.notify();
    }

    fn reference_item(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.references.rows.get(index)?;
        let key = row.key.clone();
        let item = match row.kind {
            ReferenceKind::Folder { expanded } => {
                let arrow = if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                };
                ListItem::new(("git-log-folder", index))
                    .height(rems(1.5))
                    .aria_role(gpui::Role::TreeItem)
                    .aria_label(row.label.clone())
                    .aria_checked(expanded)
                    .start_slot(Icon::new(arrow).size(IconSize::XSmall).color(Color::Muted))
                    .when(row.depth > 0, |item| {
                        item.child(
                            Icon::new(if expanded {
                                IconName::FolderOpen
                            } else {
                                IconName::Folder
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        )
                    })
                    .child(
                        Label::new(row.label.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.references.toggle(key.clone());
                        this.references.rebuild();
                        cx.notify();
                    }))
            }
            ReferenceKind::Branch { .. } | ReferenceKind::Tag => {
                let icon = match row.kind {
                    ReferenceKind::Tag => IconName::Bookmark,
                    _ => IconName::GitBranch,
                };
                self.filter_item(
                    index + 2,
                    row.label.clone(),
                    icon,
                    LogSource::Branch(key.clone()),
                    cx,
                )
                .map(|item| match row.kind {
                    ReferenceKind::Branch {
                        tracking: Some(status),
                    } if status.ahead > 0 || status.behind > 0 => {
                        item.end_slot(tracking_counts(status))
                    }
                    _ => item,
                })
                .when(matches!(row.kind, ReferenceKind::Tag), |item| {
                    item.tooltip(move |_, cx| Tooltip::simple(key.clone(), cx))
                })
            }
        };
        let indent = row.depth + usize::from(!matches!(row.kind, ReferenceKind::Folder { .. }));
        let item = item.indent_level(indent.min(6)).indent_step_size(px(12.));
        if matches!(row.kind, ReferenceKind::Branch { .. }) {
            Some(self.with_branch_menu(item, row.key.clone()))
        } else {
            Some(item.into_any_element())
        }
    }

    fn with_branch_menu(&self, item: ListItem, reference: SharedString) -> AnyElement {
        let Some((repository, _)) = &self.graph else {
            return item.into_any_element();
        };
        let repository = repository.clone();
        let workspace = self.workspace.clone();
        let id: SharedString = format!("git-log-branch-menu-{reference}").into();
        let tooltip = if self.references.current.as_ref() == Some(&reference) {
            format!("{} · {reference}", ui::t("Current Branch")).into()
        } else {
            reference.clone()
        };
        let item = item.aria_label(tooltip.clone());
        ui::right_click_menu(id)
            .trigger(move |active, _, _| {
                if active {
                    item.toggle_state(true)
                } else {
                    item.tooltip(move |_, cx| Tooltip::simple(tooltip.clone(), cx))
                }
            })
            .maybe_menu(move |window, cx| {
                crate::branch_actions::branch_menu(&workspace, &repository, &reference, window, cx)
            })
            .into_any_element()
    }

    fn filter_item(
        &self,
        index: usize,
        label: SharedString,
        icon: IconName,
        source: LogSource,
        cx: &Context<Self>,
    ) -> ListItem {
        let selected = self
            .active_graph()
            .is_some_and(|graph| graph.read(cx).log_filter() == &source);
        let current_branch = matches!(&source, LogSource::Branch(name) if self.references.current.as_ref() == Some(name));
        let favorite =
            matches!(&source, LogSource::Branch(name) if self.references.favorites.contains(name));
        ListItem::new(("git-log-filter", index))
            .height(rems(1.5))
            .aria_role(gpui::Role::TreeItem)
            .aria_label(label.clone())
            .toggle_state(selected)
            .start_slot(
                Icon::new(if favorite {
                    IconName::StarFilled
                } else if current_branch {
                    IconName::Bookmark
                } else {
                    icon
                })
                .size(IconSize::Small)
                .color(if current_branch || favorite {
                    Color::Warning
                } else if selected {
                    Color::Accent
                } else {
                    Color::Muted
                }),
            )
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .when(current_branch, |label| {
                        label.weight(gpui::FontWeight::BOLD).when(
                            cx.theme().appearance() == theme::Appearance::Dark,
                            |label| label.color(Color::Warning),
                        )
                    })
                    .truncate(),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(graph) = this.active_graph() {
                    graph.update(cx, |graph, cx| graph.set_log_filter(source.clone(), cx));
                    window.focus(&graph.focus_handle(cx), cx);
                    cx.notify();
                }
            }))
    }

    fn branch_divider(width: Pixels, cx: &Context<Self>) -> impl IntoElement {
        let highlight = cx.theme().colors().border_focused;
        div()
            .id("git-log-branch-divider")
            .debug_selector(|| "git-log-branch-divider".into())
            .absolute()
            .left(width - px(4.))
            .w(px(8.))
            .h_full()
            .block_mouse_except_scroll()
            .cursor_col_resize()
            .group("branch-divider")
            .child(
                div()
                    .ml(px(3.))
                    .w(px(2.))
                    .h_full()
                    .group_hover("branch-divider", |line| line.bg(highlight)),
            )
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    this.branch_width_ratio = None;
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .on_drag(DraggedBranchDivider, |_, _, _, cx| cx.new(|_| gpui::Empty))
    }

    fn render_branches(
        &self,
        width: Pixels,
        expanded: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let header_height = window.rem_size() * 2.25 + px(1.);
        let mut sidebar = v_flex().h_full().flex_1().min_w_0().overflow_hidden();
        if expanded && let Some(search) = &self.branch_search {
            let header = h_flex()
                .h(header_height)
                .flex_shrink_0()
                .px_1()
                .border_b_1()
                .border_color(colors.border_variant)
                .child(
                    h_flex()
                        .h(rems(1.75))
                        .flex_1()
                        .min_w_0()
                        .px_1p5()
                        .gap_1()
                        .border_1()
                        .border_color(colors.border_variant)
                        .rounded_sm()
                        .bg(colors.toolbar_background)
                        .child(
                            Icon::new(IconName::MagnifyingGlass)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .child(search.clone()),
                        )
                        .when(!search.read(cx).text(cx).is_empty(), |field| {
                            field.child(
                                IconButton::new("clear-branch-filter", IconName::Close)
                                    .icon_size(IconSize::XSmall)
                                    .aria_label(ui::t("Clear Branch Filter"))
                                    .tooltip(Tooltip::text(ui::t("Clear Branch Filter")))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(search) = &this.branch_search {
                                            search
                                                .update(cx, |editor, cx| editor.clear(window, cx));
                                            window.focus(&search.focus_handle(cx), cx);
                                        }
                                    })),
                            )
                        }),
                );
            sidebar = sidebar.child(header);
        }
        if expanded
            && let Some((repository, _)) = &self.graph
            && let Some(graph) = self.active_graph()
        {
            let repository = repository.read(cx);
            let count = self.references.rows.len();
            let current = repository
                .branch
                .as_ref()
                .map(|branch| format!("HEAD · {}", branch.name()))
                .unwrap_or_else(|| "HEAD".to_string());
            let show_current = repository.head_commit.is_some()
                && current.to_lowercase().contains(&self.references.query);
            let all_branches = if let LogSource::Branch(name) = graph.read(cx).log_filter() {
                let title = name
                    .strip_prefix("refs/heads/")
                    .or_else(|| name.strip_prefix("refs/remotes/"))
                    .unwrap_or(name);
                let tooltip = if ui::is_chinese() {
                    format!("显示所有分支（清除 {title}）")
                } else {
                    format!("Show All Branches (clear {title})")
                };
                self.filter_item(
                    0,
                    title.to_owned().into(),
                    IconName::Close,
                    LogSource::All,
                    cx,
                )
                .tooltip(move |_, cx| Tooltip::simple(tooltip.clone(), cx))
            } else {
                self.filter_item(
                    0,
                    ui::t("All Branches").into(),
                    IconName::GitGraph,
                    LogSource::All,
                    cx,
                )
            };
            sidebar = sidebar
                .child(all_branches)
                .when(show_current, |sidebar| {
                    let item = self.filter_item(
                        1,
                        current.into(),
                        IconName::GitCommit,
                        LogSource::Branch("HEAD".into()),
                        cx,
                    );
                    if let Some(branch) = &repository.branch {
                        sidebar.child(
                            div()
                                .id("git-log-head-menu")
                                .w_full()
                                .child(self.with_branch_menu(item, branch.ref_name.clone())),
                        )
                    } else {
                        sidebar.child(item)
                    }
                })
                .when(
                    !show_current && count == 0 && !self.references.query.is_empty(),
                    |sidebar| {
                        sidebar.child(
                            div().px_2().child(
                                Label::new(ui::t("No matching refs"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                        )
                    },
                )
                .child(
                    uniform_list(
                        "git-log-branches-list",
                        count,
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|index| this.reference_item(index, cx))
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.branch_scroll)
                    .flex_1()
                    .min_h_0(),
                );
        }
        h_flex()
            .w(width)
            .h_full()
            .overflow_hidden()
            .flex_shrink_0()
            .border_r_1()
            .border_color(colors.border_variant)
            .bg(Workspace::agent_surface_background(&self.workspace, cx)
                .unwrap_or(colors.panel_background))
            .child(self.render_branch_toolbar(expanded, header_height, cx))
            .when(expanded, |branches| branches.child(sidebar))
    }
}

impl Render for GitLogPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        div()
            .key_context(if self.active_tab == GitTab::Timeline {
                "GitLogPanel GitTimeline"
            } else {
                "GitLogPanel"
            })
            .when(self.active_tab == GitTab::Timeline, |view| {
                self.bind_timeline_actions(view, cx)
            })
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .on_drag_move::<DraggedBranchDivider>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedBranchDivider>, _, cx| {
                    let available = event.bounds.size.width;
                    if available > px(0.) {
                        let desired = event.event.position.x - event.bounds.left();
                        this.branch_width_ratio =
                            Some(branch_width(available, desired) / available);
                        cx.notify();
                    }
                },
            ))
            .on_drop::<DraggedBranchDivider>(|_, _, _| {})
            .child(container_query(move |size, window, cx| {
                panel.update(cx, |panel, cx| {
                    let mut content = h_flex()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden();
                    if let Some((repository, _)) = &panel.graph {
                        let repository = repository.clone();
                        if let Some(graph) = panel.active_graph() {
                            let expanded = panel.show_branches.unwrap_or(size.width >= px(840.));
                            let width = if expanded {
                                let desired = panel.branch_width_ratio.map_or_else(
                                    || (size.width * 0.20).clamp(px(230.), px(255.)),
                                    |ratio| size.width * ratio,
                                );
                                branch_width(size.width, desired).round()
                            } else {
                                (window.rem_size() * 2.25 + px(1.)).min(size.width)
                            };
                            graph.update(cx, |graph, cx| {
                                graph.set_log_panel_width((size.width - width).max(px(0.)), cx)
                            });
                            content = content
                                .child(panel.render_branches(width, expanded, window, cx))
                                .child(
                                    div()
                                        .h_full()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(graph.clone()),
                                )
                                .when(expanded, |content| {
                                    content.child(Self::branch_divider(width, cx))
                                });
                        } else if panel.active_tab == GitTab::Timeline {
                            content = content.child(panel.render_timeline(size.width, cx));
                        } else if panel.active_tab == GitTab::Console {
                            content =
                                content.child(panel.render_console(&repository, size.width, cx));
                        } else {
                            content =
                                content.child(panel.render_worktrees(&repository, size.width, cx));
                        }
                    } else {
                        content = content.justify_center().child(
                            Label::new(ui::t("No active Git repository")).color(Color::Muted),
                        );
                    }
                    v_flex()
                        .size_full()
                        .child(panel.render_title_bar(size.width, window, cx))
                        .child(content)
                })
            }))
    }
}

impl EventEmitter<PanelEvent> for GitLogPanel {}

impl Focusable for GitLogPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for GitLogPanel {
    fn persistent_name() -> &'static str {
        "GitLogPanel"
    }

    fn panel_key() -> &'static str {
        Self::persistent_name()
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(340.)
    }

    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(160.))
    }

    fn activation_priority(&self) -> u32 {
        4
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.active_tab == GitTab::Timeline
            && let Some(search) = self.timeline.search_focus(cx)
        {
            return search;
        }
        self.active_graph()
            .map(|graph| graph.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        GitPanelSettings::get_global(cx)
            .button
            .then_some(IconName::GitGraph)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Git Log"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active {
            self.sync_repository(window, cx);
            if self.active_tab == GitTab::Timeline {
                self.enter_timeline(window, cx);
            }
        } else {
            self.timeline.cancel();
            self.console_timer = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;

    #[test]
    fn branch_tree_preserves_namespaces_and_expansion_across_search() {
        let branches = [
            "refs/heads/main",
            "refs/heads/feature/editor",
            "refs/heads/feature/agent/panel",
            "refs/heads/feature/agent/search",
            "refs/remotes/origin/feature/editor",
        ]
        .map(|name| Branch {
            ref_name: name.into(),
            is_head: name == "refs/heads/main",
            upstream: None,
            most_recent_commit: None,
        });
        let mut tree = ReferenceTree::default();
        tree.reset();
        tree.tags.push("refs/tags/feature/editor".into());
        tree.update_refs(&branches);
        let keys = |tree: &ReferenceTree| {
            tree.rows
                .iter()
                .map(|row| row.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&tree),
            [
                "refs/heads",
                "refs/heads/feature",
                "refs/heads/main",
                "refs/remotes",
                "refs/tags"
            ]
            .map(SharedString::from)
        );
        tree.toggle("refs/heads/feature".into());
        tree.rebuild();
        let before_search = keys(&tree);
        assert!(
            before_search
                .iter()
                .any(|key| key == "refs/heads/feature/agent")
        );
        assert!(!before_search.iter().any(|key| key.ends_with("/panel")));
        tree.query = "feature/editor".into();
        tree.rebuild();
        let matches = tree
            .rows
            .iter()
            .filter(|row| row.label == "editor")
            .map(|row| (row.key.as_str(), row.depth))
            .collect::<Vec<_>>();
        assert_eq!(
            matches,
            [
                ("refs/heads/feature/editor", 2),
                ("refs/remotes/origin/feature/editor", 3),
                ("refs/tags/feature/editor", 2)
            ]
        );
        tree.query.clear();
        tree.rebuild();
        assert_eq!(keys(&tree), before_search);
        tree.toggle("refs/heads/feature/agent".into());
        tree.rebuild();
        assert!(
            tree.rows
                .iter()
                .any(|row| row.label == "panel" && row.depth == 3)
        );
        tree.reset();
        assert!(tree.rows.is_empty() && tree.tags.is_empty());
    }

    #[test]
    fn favorites_keep_nested_folders_contiguous_across_search_and_collapse() {
        let branches = [
            "refs/heads/alpha",
            "refs/heads/feature/alpha",
            "refs/heads/feature/zeta",
            "refs/remotes/origin/zeta",
        ]
        .map(|reference| Branch {
            ref_name: reference.into(),
            is_head: false,
            upstream: None,
            most_recent_commit: None,
        });
        let mut tree = ReferenceTree::default();
        tree.reset();
        tree.update_refs(&branches);
        tree.toggle_favorite("refs/heads/feature/zeta".into());
        tree.toggle_favorite("refs/remotes/origin/zeta".into());
        tree.expand_all(true);
        let keys = |tree: &ReferenceTree| {
            tree.rows
                .iter()
                .map(|row| row.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&tree),
            [
                "refs/heads",
                "refs/heads/feature",
                "refs/heads/feature/zeta",
                "refs/heads/feature/alpha",
                "refs/heads/alpha",
                "refs/remotes",
                "refs/remotes/origin",
                "refs/remotes/origin/zeta"
            ]
            .map(SharedString::from)
        );
        tree.expand_all(false);
        assert_eq!(
            keys(&tree),
            ["refs/heads", "refs/remotes"].map(SharedString::from)
        );
        tree.query = "zeta".into();
        tree.expand_all(true);
        assert_eq!(tree.rows.len(), 6);
        tree.expand_all(false);
        assert_eq!(tree.rows.len(), 2);
        assert_eq!(tree.reveal("refs/heads/feature/zeta"), Some(2));
        assert!(tree.query.is_empty());
        tree.toggle_favorite("refs/heads/feature/zeta".into());
        assert_eq!(
            keys(&tree).get(1).map(SharedString::as_str),
            Some("refs/heads/alpha")
        );
        tree.reset();
        assert!(tree.favorites.is_empty());
    }

    #[test]
    fn sidebar_preserves_room_for_the_log() {
        assert_eq!(branch_width(px(1000.), px(-20.)), px(144.));
        assert_eq!(branch_width(px(1000.), px(800.)), px(600.));
        assert_eq!(branch_width(px(600.), px(590.)), px(280.));
        assert_eq!(branch_width(px(0.), px(200.)), px(0.));
    }

    #[test]
    fn switching_branches_reveals_new_head_once() {
        let mut tree = ReferenceTree::default();
        tree.reset();
        let branch = Branch {
            ref_name: "refs/heads/topic/nested/head".into(),
            is_head: true,
            upstream: None,
            most_recent_commit: None,
        };
        tree.update_refs(std::slice::from_ref(&branch));
        assert!(tree.rows.iter().any(|row| row.key == branch.ref_name));
        tree.toggle("refs/heads/topic".into());
        tree.update_refs(std::slice::from_ref(&branch));
        assert!(!tree.rows.iter().any(|row| row.key == branch.ref_name));
    }

    #[gpui::test]
    async fn test_lazy_git_log_tracks_active_repository(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let roots = [
            Path::new(util::path!("/alpha")),
            Path::new(util::path!("/beta")),
        ];
        for root in roots {
            fs.insert_tree(root, json!({".git": {}, "file.txt": "text"}))
                .await;
            fs.set_branch_name(&root.join(".git"), Some("main"));
        }
        let project = Project::test(fs, roots, cx).await;
        cx.run_until_parked();
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        let panel = workspace.read_with(&*cx, |workspace, cx| {
            workspace
                .panel::<GitLogPanel>(cx)
                .expect("registered log panel")
        });
        let (first, second) = project.read_with(&*cx, |project, cx| {
            let first = project.active_repository(cx).expect("active repository");
            let second = project
                .repositories(cx)
                .values()
                .find(|repo| *repo != &first)
                .cloned()
                .expect("other repository");
            (first, second)
        });
        panel.read_with(&*cx, |panel, _| assert!(panel.graph.is_none()));

        cx.update(|window, cx| open(&workspace.downgrade(), None, window, cx));
        cx.run_until_parked();
        let graph = panel.read_with(&*cx, |panel, _| {
            let (repo, graph) = panel.graph.as_ref().expect("visible log");
            assert_eq!(repo, &first);
            graph.clone()
        });
        cx.update(|window, cx| open(&workspace.downgrade(), None, window, cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.graph.as_ref().map(|(_, graph)| graph), Some(&graph));
        });
        workspace.read_with(&*cx, |workspace, cx| {
            assert!(workspace.bottom_dock().read(cx).is_open());
            assert_eq!(workspace.items_of_type::<GitGraph>(cx).count(), 0);
        });

        panel.update(cx, |panel, cx| {
            panel.show_branches = Some(true);
            cx.notify();
        });
        let divider = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("git-log-branch-divider")
                .expect("branch resize handle")
                .center()
        };
        let start = divider(cx);
        let end = start + gpui::point(px(60.), px(0.));
        let button = gpui::MouseButton::Left;
        let modifiers = gpui::Modifiers::none();
        cx.simulate_mouse_move(start, None, modifiers);
        cx.simulate_mouse_down(start, button, modifiers);
        cx.simulate_mouse_move(
            start + gpui::point(px(10.), px(0.)),
            Some(button),
            modifiers,
        );
        cx.simulate_mouse_move(end, Some(button), modifiers);
        cx.simulate_mouse_up(end, button, modifiers);
        cx.run_until_parked();
        assert!((divider(cx).x - end.x).abs() <= px(1.));

        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let bounds = cx.debug_bounds(selector).expect("visible Git control");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click(cx, "ICON-Star");
        panel.read_with(&*cx, |panel, cx| {
            assert!(panel.references.favorites.contains("refs/heads/main"));
            assert_eq!(graph.read(cx).log_filter(), &LogSource::All);
        });
        click(cx, "ICON-ChevronDownUp");
        panel.read_with(&*cx, |panel, _| {
            assert!(panel.references.expanded.is_empty());
        });
        click(cx, "ICON-Crosshair");
        panel.read_with(&*cx, |panel, cx| {
            assert!(panel.references.expanded.contains("refs/heads"));
            assert_eq!(
                graph.read(cx).log_filter(),
                &LogSource::Branch("refs/heads/main".into())
            );
        });
        graph.update(cx, |graph, cx| graph.set_log_filter(LogSource::All, cx));
        click(cx, "git-timeline-tab");
        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.active_tab, GitTab::Timeline);
            assert_eq!(
                panel.git_store.read(cx).active_repository().as_ref(),
                Some(&first)
            );
        });
        click(cx, "git-console-tab");
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.active_tab, GitTab::Console);
            assert!(panel.active_graph().is_none());
        });
        let console = cx.debug_bounds("git-console-tab").expect("console tab");
        cx.simulate_click(
            gpui::point(console.right() - px(12.), console.center().y),
            modifiers,
        );
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert!(!panel.show_console);
            assert_eq!(panel.active_tab, GitTab::Log(0));
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.select_tab(GitTab::Console, window, cx)
        });
        panel.read_with(&*cx, |panel, _| assert!(panel.show_console));
        click(cx, "git-worktrees-tab");
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.active_tab, GitTab::Worktrees)
        });
        cx.update(|window, cx| open(&workspace.downgrade(), None, window, cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.active_graph(), Some(&graph))
        });
        click(cx, "git-log-new-tab");
        panel.update(cx, |panel, cx| {
            assert_eq!(panel.active_tab, GitTab::Log(1));
            let additional = panel.active_graph().expect("new log");
            assert_ne!(additional, &graph);
            additional.update(cx, |graph, cx| {
                graph.set_log_filter(LogSource::Branch("HEAD".into()), cx)
            });
            assert_eq!(graph.read(cx).log_filter(), &LogSource::All);
        });
        second.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.graph.as_ref().map(|(repo, _)| repo), Some(&second));
            assert!(panel.references.favorites.is_empty());
            assert!(panel.extra_logs.is_empty());
            assert_eq!(panel.active_tab, GitTab::Log(0));
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<GitLogPanel>(window, cx);
        });
        first.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| assert!(panel.graph.is_none()));
        cx.update(|window, cx| open(&workspace.downgrade(), None, window, cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert!(panel.references.favorites.contains("refs/heads/main"));
            assert_ne!(panel.active_graph(), Some(&graph));
        });
    }
}
