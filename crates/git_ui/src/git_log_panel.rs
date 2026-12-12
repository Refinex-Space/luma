use crate::{git_graph::GitGraph, git_panel_settings::GitPanelSettings};
use collections::HashSet;
use editor::{Editor, EditorEvent};
use git::{
    Oid,
    repository::{Branch, LogOrder, LogSource},
};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, ScrollStrategy, UniformListScrollHandle,
    WeakEntity, actions, container_query, uniform_list,
};
use project::git_store::{GitGraphEvent, GitStore, GitStoreEvent, Repository, RepositoryEvent};
use settings::Settings;
use ui::{ListItem, ListItemSpacing, Tooltip, prelude::*};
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
        GitLogPanel {
            workspace: workspace.weak_handle(),
            git_store,
            focus_handle: cx.focus_handle(),
            active: false,
            graph: None,
            branch_search: None,
            branch_scroll: UniformListScrollHandle::new(),
            show_branches: None,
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
    if let (Some(panel), Some(sha)) = (panel, sha) {
        panel.update(cx, |panel, cx| {
            if let Some((_, graph)) = &panel.graph {
                graph.update(cx, |graph, cx| graph.reveal_log_commit(sha, window, cx));
                cx.notify();
            }
        });
    }
}

#[derive(Default)]
struct ReferenceTree {
    rows: Vec<ReferenceRow>,
    tags: Vec<SharedString>,
    sorted_refs: Vec<(SharedString, bool)>,
    expanded: HashSet<SharedString>,
    search_collapsed: HashSet<SharedString>,
    query: String,
}

struct ReferenceRow {
    key: SharedString,
    label: SharedString,
    depth: usize,
    kind: ReferenceKind,
}

enum ReferenceKind {
    Folder { expanded: bool },
    Branch { current: bool },
    Tag,
}

impl ReferenceTree {
    fn reset(&mut self, branches: &[Branch]) {
        *self = Self::default();
        self.expanded.insert("refs/heads".into());
        if let Some(head) = branches.iter().find(|branch| branch.is_head) {
            for (offset, _) in head.ref_name.match_indices('/').skip(2) {
                self.expanded
                    .insert(head.ref_name[..offset].to_owned().into());
            }
        }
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

    fn update_refs(&mut self, branches: &[Branch]) {
        self.sorted_refs = branches
            .iter()
            .map(|branch| (branch.ref_name.clone(), branch.is_head))
            .chain(self.tags.iter().map(|reference| (reference.clone(), false)))
            .collect::<Vec<_>>();
        self.sorted_refs
            .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.rows.clear();

        // Sorted full refs keep every directory contiguous, even when local,
        // remote and tag names share the same prefix.
        let mut seen = HashSet::default();
        'reference: for (reference, current) in &self.sorted_refs {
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
                    ReferenceKind::Branch { current: *current }
                },
                key: reference.clone(),
            });
        }
    }
}

struct GitLogPanel {
    workspace: WeakEntity<Workspace>,
    git_store: Entity<GitStore>,
    focus_handle: FocusHandle,
    active: bool,
    graph: Option<(Entity<Repository>, Entity<GitGraph>)>,
    branch_search: Option<Entity<Editor>>,
    branch_scroll: UniformListScrollHandle,
    show_branches: Option<bool>,
    references: ReferenceTree,
}

impl GitLogPanel {
    fn on_git_event(
        &mut self,
        _: &Entity<GitStore>,
        event: &GitStoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                if let Some((repository, graph)) = &self.graph {
                    let selected_tag = matches!(graph.read(cx).log_filter(), LogSource::Branch(name) if name.starts_with("refs/tags/"));
                    if selected_tag {
                        graph.update(cx, |graph, cx| graph.set_log_filter(LogSource::All, cx));
                    }
                    if self.active {
                        repository.update(cx, |repo, cx| {
                            repo.graph_data(LogSource::All, LogOrder::DateOrder, 0..0, cx);
                        });
                    }
                }
                self.rebuild_references(cx);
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
        let repository = self.git_store.read(cx).active_repository();
        if !self.active {
            if self.graph.as_ref().map(|(repo, _)| repo) != repository.as_ref() {
                self.graph = None;
                self.branch_search = None;
            }
            return;
        }
        if self.graph.as_ref().map(|(repo, _)| repo) != repository.as_ref() {
            let focused = self.focus_handle.contains_focused(window, cx);
            self.references = ReferenceTree::default();
            self.branch_search = repository.as_ref().map(|repo| {
                self.references.reset(&repo.read(cx).branch_list);
                let search = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text(ui::t("Branches or tags…"), window, cx);
                    editor
                });
                cx.subscribe(&search, |this, editor, event, cx| {
                    if let EditorEvent::BufferEdited = event {
                        this.references.query = editor.read(cx).text(cx).trim().to_lowercase();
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
                let graph = cx.new(|cx| {
                    GitGraph::new_for_log_panel(
                        repo.read(cx).id,
                        self.git_store.clone(),
                        self.workspace.clone(),
                        window,
                        cx,
                    )
                });
                (repo, graph)
            });
            self.refresh_tags(cx);
            if focused {
                window.focus(&self.activation_focus_handle(cx), cx);
            }
        } else if let Some((repository, graph)) = &self.graph {
            let repo = repository.read(cx);
            if let LogSource::Branch(reference) = graph.read(cx).log_filter() {
                let replacement = if reference.as_ref() == "HEAD" {
                    repo.head_commit.is_none().then_some(LogSource::All)
                } else if reference.starts_with("refs/tags/") {
                    None
                } else {
                    (!repo
                        .branch_list
                        .iter()
                        .any(|branch| &branch.ref_name == reference))
                    .then_some(LogSource::All)
                };
                if let Some(source) = replacement {
                    graph.update(cx, |graph, cx| graph.set_log_filter(source, cx));
                }
            }
        }
        self.rebuild_references(cx);
    }

    fn refresh_tags(&mut self, cx: &App) {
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
                    .spacing(ListItemSpacing::Sparse)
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
                    ReferenceKind::Branch { current: true } => IconName::GitCommit,
                    _ => IconName::GitBranch,
                };
                self.filter_item(
                    index + 2,
                    row.label.clone(),
                    icon,
                    LogSource::Branch(key.clone()),
                    cx,
                )
                .when(matches!(row.kind, ReferenceKind::Tag), |item| {
                    item.tooltip(move |_, cx| Tooltip::simple(key.clone(), cx))
                })
            }
        };
        let indent = row.depth + usize::from(!matches!(row.kind, ReferenceKind::Folder { .. }));
        let item = item.indent_level(indent).indent_step_size(px(16.));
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
        let tooltip = reference.clone();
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
            .graph
            .as_ref()
            .is_some_and(|(_, graph)| graph.read(cx).log_filter() == &source);
        let current_branch = matches!(&source, LogSource::Branch(name) if name != "HEAD")
            && icon == IconName::GitCommit;
        ListItem::new(("git-log-filter", index))
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .start_slot(Icon::new(icon).size(IconSize::Small).color(
                if selected || current_branch {
                    Color::Accent
                } else {
                    Color::Muted
                },
            ))
            .child(
                Label::new(label.clone())
                    .size(LabelSize::Small)
                    .when(current_branch, |label| {
                        label.weight(gpui::FontWeight::SEMIBOLD)
                    })
                    .truncate(),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some((_, graph)) = &this.graph {
                    graph.update(cx, |graph, cx| graph.set_log_filter(source.clone(), cx));
                    window.focus(&graph.focus_handle(cx), cx);
                    this.show_branches = None;
                    cx.notify();
                }
            }))
    }

    fn render_branches(&self, expanded: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let mut header = h_flex().h_8().min_w_0().gap_1().child(
            IconButton::new("git-log-branches", IconName::GitBranch)
                .toggle_state(expanded)
                .tooltip(move |_, cx| {
                    Tooltip::simple(
                        if expanded {
                            ui::t("Hide Branches")
                        } else {
                            ui::t("Show Branches")
                        },
                        cx,
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_branches = Some(!expanded);
                    if expanded {
                        window.focus(&this.activation_focus_handle(cx), cx);
                    } else if let Some(search) = &this.branch_search {
                        window.focus(&search.focus_handle(cx), cx);
                    }
                    cx.notify();
                })),
        );
        if expanded && let Some(search) = &self.branch_search {
            let query = search.read(cx).text(cx);
            header = header.flex_1().child(
                h_flex()
                    .h_8()
                    .flex_1()
                    .min_w_0()
                    .px_1p5()
                    .border_1()
                    .border_color(colors.border_variant)
                    .rounded_md()
                    .bg(colors.toolbar_background)
                    .child(search.clone())
                    .when(!query.is_empty(), |field| {
                        field.child(
                            IconButton::new("clear-branch-filter", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Clear Branch Filter")))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(search) = &this.branch_search {
                                        search.update(cx, |editor, cx| {
                                            editor.set_text("", window, cx)
                                        });
                                        window.focus(&search.focus_handle(cx), cx);
                                    }
                                })),
                        )
                    }),
            );
        }

        let mut sidebar = v_flex()
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .when(expanded, |sidebar| sidebar.w(rems(13.)))
            .child(
                h_flex()
                    .p_1p5()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(header),
            );
        if expanded && let Some((repository, graph)) = &self.graph {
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
        sidebar
    }
}

impl Render for GitLogPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        div()
            .key_context("GitLogPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .child(container_query(move |size, _, cx| {
                panel.update(cx, |panel, cx| {
                    let expanded = panel.show_branches.unwrap_or(size.width >= px(840.));
                    let mut content = h_flex().size_full();
                    if let Some((_, graph)) = &panel.graph {
                        content = content.child(panel.render_branches(expanded, cx)).child(
                            div()
                                .h_full()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .child(graph.clone()),
                        );
                    } else {
                        content = content.justify_center().child(
                            Label::new(ui::t("No active Git repository")).color(Color::Muted),
                        );
                    }
                    content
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
        self.graph
            .as_ref()
            .map(|(_, graph)| graph.focus_handle(cx))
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
        tree.reset(&branches);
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
        tree.reset(&[]);
        assert!(tree.rows.is_empty() && tree.tags.is_empty());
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

        second.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| {
            assert_eq!(panel.graph.as_ref().map(|(repo, _)| repo), Some(&second));
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<GitLogPanel>(window, cx);
        });
        first.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, _| assert!(panel.graph.is_none()));
    }
}
