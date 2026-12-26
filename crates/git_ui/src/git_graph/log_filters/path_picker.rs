use super::*;
use futures::{FutureExt as _, future::Shared};
use ui::Checkbox;
use util::{paths::PathStyle, rel_path::RelPath};

#[derive(Clone)]
struct Candidate {
    path: RepoPath,
    directory: bool,
}

fn relative_path(input: &str) -> Option<RepoPath> {
    if input.contains('\0') {
        return None;
    }
    let path = RelPath::new(input.as_ref(), PathStyle::local()).ok()?;
    (!path.is_empty()).then(|| RepoPath::from_rel_path(&path))
}

fn path_matches(paths: &[Candidate], input: &str) -> Vec<Candidate> {
    if input.is_empty() {
        return paths.to_vec();
    }
    let Some(path) = relative_path(input) else {
        return Vec::new();
    };
    let query = path.as_unix_str().to_lowercase();
    let mut matches = paths
        .iter()
        .filter(|candidate| candidate.path.as_unix_str().to_lowercase().contains(&query))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(exact) = matches.iter().position(|candidate| candidate.path == path) {
        matches.rotate_left(exact);
    } else {
        // The path can have been renamed or deleted since the commit being sought.
        matches.push(Candidate {
            path,
            directory: input.ends_with('/'),
        });
    }
    matches
}

pub(super) struct PathPicker {
    graph: WeakEntity<GitGraph>,
    candidates: Shared<Task<Arc<[Candidate]>>>,
    checked: Vec<RepoPath>,
    matches: Vec<Candidate>,
    selected: usize,
    loading: bool,
}

impl PathPicker {
    pub(super) fn open(
        graph: &Entity<GitGraph>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<Picker<Self>>> {
        let state = graph.read(cx);
        let repository = state.get_repository(cx)?.read(cx).snapshot();
        let checked = state.filters.query.paths.clone();
        let workspace = state.workspace.upgrade()?;
        let worktrees = workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).snapshot())
            .filter(|tree| {
                tree.abs_path()
                    .starts_with(&repository.work_directory_abs_path)
                    || repository
                        .work_directory_abs_path
                        .starts_with(tree.abs_path())
            })
            .collect::<Vec<_>>();
        let candidates = cx
            .background_spawn({
                let checked = checked.clone();
                async move {
                    let mut paths = BTreeMap::default();
                    for tree in worktrees {
                        for entry in tree.entries(false, 0) {
                            let Some(path) =
                                repository.abs_path_to_repo_path(&tree.absolutize(&entry.path))
                            else {
                                continue;
                            };
                            if !path.is_empty()
                                && !path.components().any(|component| component == ".git")
                            {
                                paths.insert(path, entry.is_dir());
                            }
                        }
                    }
                    let mut candidates = Vec::with_capacity(paths.len() + checked.len());
                    for path in checked {
                        let directory = paths.remove(&path).unwrap_or_default();
                        candidates.push(Candidate { path, directory });
                    }
                    candidates.extend(
                        paths
                            .into_iter()
                            .map(|(path, directory)| Candidate { path, directory }),
                    );
                    Arc::from(candidates)
                }
            })
            .shared();
        let delegate = Self {
            graph: graph.downgrade(),
            candidates,
            checked,
            matches: Vec::new(),
            selected: 0,
            loading: true,
        };
        Some(cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .popover()
                .initial_width(rems(24.))
                .max_height(rems(20.))
        }))
    }

    fn toggle(&mut self, index: usize) {
        let Some(candidate) = self.matches.get(index) else {
            return;
        };
        if let Some(index) = self.checked.iter().position(|path| path == &candidate.path) {
            self.checked.remove(index);
        } else {
            self.checked.push(candidate.path.clone());
        }
    }

    fn apply(&self, cx: &mut Context<Picker<Self>>) {
        self.graph
            .update(cx, |graph, cx| {
                let mut query = graph.filters.query.clone();
                query.paths.clone_from(&self.checked);
                graph.set_log_filter_query(query, cx);
            })
            .log_err();
        cx.emit(DismissEvent);
    }
}

impl PickerDelegate for PathPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "Git log paths"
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
        ui::t("Repository-relative file or folder…").into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(
            if self.loading {
                ui::t("Loading…")
            } else {
                ui::t("Enter a repository-relative path")
            }
            .into(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self.candidates.clone();
        let matches = cx.background_spawn(async move { path_matches(&candidates.await, &query) });
        cx.spawn(async move |this, cx| {
            let matches = matches.await;
            this.update(cx, |picker, _| {
                picker.delegate.loading = false;
                picker.delegate.matches = matches;
                picker.delegate.selected = 0;
            })
            .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.matches.get(self.selected).is_none() {
            return;
        }
        self.toggle(self.selected);
        if secondary {
            cx.notify();
        } else {
            self.apply(cx);
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let candidate = self.matches.get(index)?;
        let checked = self.checked.contains(&candidate.path);
        let label = candidate.path.as_unix_str().to_owned();
        let icon = if candidate.directory {
            IconName::Folder
        } else {
            IconName::File
        };
        Some(
            ListItem::new(("log-path", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .aria_label(label.clone())
                .start_slot(
                    Checkbox::new(("check-log-path", index), checked.into()).on_click(cx.listener(
                        move |picker, _, _, cx| {
                            cx.stop_propagation();
                            picker.delegate.toggle(index);
                            cx.notify();
                        },
                    )),
                )
                .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                .child(Label::new(label.clone()).truncate())
                .tooltip(move |_, cx| Tooltip::simple(label.clone(), cx)),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("clear-log-paths", ui::t("Clear"))
                        .aria_label(ui::t("Clear Path Filter"))
                        .on_click(cx.listener(|picker, _, _, cx| {
                            picker.delegate.checked.clear();
                            picker.delegate.apply(cx);
                        })),
                )
                .child(div().flex_1())
                .child(
                    Label::new(format!("{} ({})", ui::t("Paths"), self.checked.len()))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("apply-log-paths", ui::t("Apply"))
                        .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                        .on_click(cx.listener(|picker, _, _, cx| picker.delegate.apply(cx))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_graph::tests::{init_test, open_git_graph_with_history};

    #[gpui::test]
    async fn log_filters_cancel_pending_queries_and_recover_from_a_failed_load(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let sha = Oid::from_bytes(&[1; 20]).expect("oid");
        let (_project, graph, cx) = open_git_graph_with_history(&fs, &[sha], cx).await;
        let picker = cx
            .update(|window, cx| PathPicker::open(&graph, window, cx))
            .expect("path picker");
        cx.run_until_parked();
        picker.update(cx, |picker, _| {
            let index = picker
                .delegate
                .matches
                .iter()
                .position(|candidate| candidate.path.as_unix_str() == "file.txt")
                .expect("project file");
            picker.delegate.toggle(index);
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("deleted [file]", window, cx);
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.confirm(false, window, cx);
        });
        graph.update(cx, |graph, cx| {
            assert_eq!(graph.filters.query.paths.len(), 2);
            graph.set_log_text_filter("bad[".into(), true, true, cx);
            assert!(graph.filters.regex_active());
            assert_eq!(graph.filters.query.paths.len(), 2);
            graph.clear_metadata_filters(cx);
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert!(!graph.filters.active() && !graph.filters.failed);
            assert_eq!(graph.commit_count_and_loading_state(cx), (1, false));
            // The fake repository doesn't implement Git log queries.
            graph.set_log_text_filter("bad[".into(), true, true, cx);
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert!(graph.filters.failed);
            graph.set_log_text_filter("bad[".into(), true, true, cx);
            assert!(graph.filters.loading.is_some());
            graph.set_log_text_filter(SharedString::default(), true, true, cx);
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert!(!graph.filters.active() && !graph.filters.failed);
            assert_eq!(graph.commit_count_and_loading_state(cx), (1, false));
        });
    }

    #[test]
    fn path_candidates_preserve_literal_and_historical_names() {
        let paths = ["src/old name", "src", "src/new name"].map(|name| Candidate {
            path: RepoPath::new(name).expect("path"),
            directory: name == "src",
        });
        let names = |query| {
            path_matches(&paths, query)
                .iter()
                .map(|entry| entry.path.as_unix_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("src/").first().map(String::as_str), Some("src"));
        assert_eq!(
            names("OLD").first().map(String::as_str),
            Some("src/old name")
        );
        assert_eq!(names("--all"), ["--all"]);
        assert_eq!(names("old [file]"), ["old [file]"]);
        assert!(names("../outside").is_empty());
        assert!(names("invalid\0path").is_empty());
        assert!(names("/tmp/outside").is_empty());
    }
}
