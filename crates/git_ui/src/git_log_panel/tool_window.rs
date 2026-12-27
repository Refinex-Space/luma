use super::*;
use crate::repository_selector::RepositorySelector;
use git::repository::Worktree;
use project::git_store::job_debug_queue::GitJobStatus;
use std::time::Duration;
use ui::{ContextMenu, PopoverMenu};
use util::ResultExt as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GitTab {
    Log(usize),
    Timeline,
    Console,
    Worktrees,
}

impl GitTab {
    fn label(self) -> SharedString {
        match self {
            Self::Log(0) => ui::t("Log").into(),
            Self::Timeline => ui::t("All Repositories").into(),
            Self::Log(index) => format!("{} {}", ui::t("Log"), index + 1).into(),
            Self::Console => ui::t("Console").into(),
            Self::Worktrees => ui::t("Worktrees").into(),
        }
    }

    fn id(self) -> String {
        match self {
            Self::Log(0) => "git-log-tab".into(),
            Self::Timeline => "git-timeline-tab".into(),
            Self::Log(index) => format!("git-log-tab-{}", index + 1),
            Self::Console => "git-console-tab".into(),
            Self::Worktrees => "git-worktrees-tab".into(),
        }
    }
}

impl GitLogPanel {
    pub(super) fn select_tab(&mut self, tab: GitTab, window: &mut Window, cx: &mut Context<Self>) {
        match tab {
            GitTab::Log(index) if index > self.extra_logs.len() => return,
            GitTab::Timeline if !self.has_timeline(cx) => return,
            GitTab::Timeline => self.enter_timeline(window, cx),
            GitTab::Console => self.show_console = true,
            GitTab::Worktrees => self.show_worktrees = true,
            _ => {}
        }
        if tab != GitTab::Timeline {
            self.timeline.cancel();
        }
        self.active_tab = tab;
        if tab != GitTab::Console {
            self.console_timer = None;
        }
        window.focus(&self.activation_focus_handle(cx), cx);
        cx.notify();
    }

    fn close_tab(&mut self, tab: GitTab, window: &mut Window, cx: &mut Context<Self>) {
        match tab {
            GitTab::Log(0) | GitTab::Timeline => return,
            GitTab::Log(index) => {
                if index > self.extra_logs.len() {
                    return;
                }
                self.extra_logs.remove(index - 1);
            }
            GitTab::Console => self.show_console = false,
            GitTab::Worktrees => self.show_worktrees = false,
        }
        if tab == self.active_tab {
            let replacement = match tab {
                GitTab::Log(index) => GitTab::Log(index.saturating_sub(1)),
                _ => GitTab::Log(0),
            };
            self.select_tab(replacement, window, cx);
        } else if let (GitTab::Log(removed), GitTab::Log(active)) = (tab, self.active_tab)
            && removed < active
        {
            self.active_tab = GitTab::Log(active - 1);
        }
        cx.notify();
    }

    fn add_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((repository, _)) = &self.graph else {
            return;
        };
        let graph = self.new_graph(repository.read(cx).id, window, cx);
        graph.update(cx, |graph, _| graph.set_log_tags(&self.references.tags));
        self.extra_logs.push(graph);
        self.select_tab(GitTab::Log(self.extra_logs.len()), window, cx);
    }

    fn tab_button(&self, tab: GitTab, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let active = self.active_tab == tab;
        let id: SharedString = tab.id().into();
        h_flex()
            .id(id)
            .debug_selector(move || tab.id())
            .role(gpui::Role::Tab)
            .aria_label(tab.label())
            .aria_selected(active)
            .h(rems(1.55))
            .border_1()
            .border_color(gpui::transparent_black())
            .rounded_md()
            .gap_1()
            .pl_2()
            .pr_1()
            .cursor_pointer()
            .when(active, |button| {
                button
                    .bg(colors.ghost_element_selected)
                    .border_color(colors.border_focused.opacity(0.5))
            })
            .when(!active, |button| {
                button.hover(|style| style.bg(colors.ghost_element_hover))
            })
            .child(
                Label::new(tab.label())
                    .size(LabelSize::Small)
                    .when(active, |label| label.weight(gpui::FontWeight::MEDIUM)),
            )
            .when(matches!(tab, GitTab::Log(0) | GitTab::Timeline), |button| {
                button.pr_2()
            })
            .when(
                !matches!(tab, GitTab::Log(0) | GitTab::Timeline),
                |button| {
                    button.child(
                        IconButton::new("close-tab", IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .size(ButtonSize::None)
                            .icon_color(Color::Muted)
                            .aria_label(format!("{} · {}", ui::t("Close Tab"), tab.label()))
                            .tooltip(Tooltip::text(ui::t("Close Tab")))
                            .on_click(cx.listener(move |panel, _, window, cx| {
                                cx.stop_propagation();
                                panel.close_tab(tab, window, cx);
                            })),
                    )
                },
            )
            .on_click(cx.listener(move |panel, _, window, cx| panel.select_tab(tab, window, cx)))
    }

    fn tab_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let active = self.active_tab;
        let panel = cx.weak_entity();
        let log_count = self.extra_logs.len() + 1;
        let timeline = self.has_timeline(cx);
        PopoverMenu::new("git-window-tabs")
            .trigger_with_tooltip(
                IconButton::new("git-window-tabs-menu", IconName::ChevronDown)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Show All Tabs")),
                Tooltip::text(ui::t("Show All Tabs")),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for tab in (0..log_count)
                        .map(GitTab::Log)
                        .chain(timeline.then_some(GitTab::Timeline))
                        .chain([GitTab::Console, GitTab::Worktrees])
                    {
                        let panel = panel.clone();
                        menu = menu.toggleable_entry(
                            tab.label(),
                            active == tab,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                panel
                                    .update(cx, |panel, cx| panel.select_tab(tab, window, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn repository_button(&self, compact: bool, cx: &App) -> impl IntoElement {
        let workspace = self.workspace.clone();
        let name = self
            .graph
            .as_ref()
            .and_then(|(repository, _)| {
                self.git_store
                    .read(cx)
                    .display_names(cx)
                    .remove(&repository.read(cx).id)
            })
            .unwrap_or_else(|| ui::t("Switch Active Repository").into());
        let menu = PopoverMenu::new("git-log-repository")
            .menu(move |window, cx| {
                let project = workspace.upgrade()?.read(cx).project().clone();
                Some(cx.new(|cx| RepositorySelector::new(project, rems(20.), window, cx)))
            })
            .anchor(gpui::Anchor::TopRight);
        if compact {
            menu.trigger_with_tooltip(
                IconButton::new("git-log-repository-button", IconName::Folder)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Switch Active Repository")),
                move |_, cx| Tooltip::simple(name.clone(), cx),
            )
        } else {
            menu.trigger_with_tooltip(
                Button::new("git-log-repository-button", name)
                    .label_size(LabelSize::Small)
                    .truncate(true)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    ),
                Tooltip::text(ui::t("Switch Active Repository")),
            )
        }
    }

    pub(super) fn render_title_bar(
        &self,
        width: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let multiple_repositories = self.git_store.read(cx).repositories().len() > 1;
        let compact = width < window.rem_size() * 45.;
        let available = width / window.rem_size()
            - match (multiple_repositories, compact) {
                (true, false) => 23.,
                (true, true) => 12.,
                (false, _) => 10.,
            };
        let tabs = (0..=self.extra_logs.len())
            .map(GitTab::Log)
            .chain(self.has_timeline(cx).then_some(GitTab::Timeline))
            .chain(self.show_console.then_some(GitTab::Console))
            .chain(self.show_worktrees.then_some(GitTab::Worktrees));
        let tab_count = self.extra_logs.len()
            + 1
            + usize::from(self.show_console)
            + usize::from(self.show_worktrees)
            + usize::from(self.has_timeline(cx));
        let active_only = available < 5.5 * tab_count as f32;
        h_flex()
            .w_full()
            .h(rems(2.25))
            .flex_shrink_0()
            .px_1p5()
            .gap_0p5()
            .overflow_hidden()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when(width >= window.rem_size() * 18., |bar| {
                bar.child(
                    div().px_1p5().child(
                        Label::new("Git")
                            .weight(gpui::FontWeight::BOLD)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .children(
                tabs.filter(|tab| !active_only || *tab == self.active_tab)
                    .map(|tab| self.tab_button(tab, cx)),
            )
            .child(
                div().debug_selector(|| "git-log-new-tab".into()).child(
                    IconButton::new("new-log", IconName::Plus)
                        .icon_size(IconSize::Small)
                        .disabled(self.graph.is_none())
                        .aria_label(ui::t("New Log Tab"))
                        .tooltip(Tooltip::text(ui::t("New Log Tab")))
                        .on_click(cx.listener(|panel, _, window, cx| panel.add_log(window, cx))),
                ),
            )
            .child(self.tab_menu(cx))
            .child(div().flex_1())
            .when(multiple_repositories, |bar| {
                bar.child(
                    div()
                        .min_w_0()
                        .max_w(rems(13.))
                        .child(self.repository_button(compact, cx)),
                )
            })
            .child(
                IconButton::new("git-log-hide", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Hide Git Tool Window"))
                    .tooltip(Tooltip::text(ui::t("Hide Git Tool Window")))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
            )
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.as_millis() == 0 {
        format!("{} µs", duration.as_micros())
    } else if duration.as_secs() == 0 {
        format!("{} ms", duration.as_millis())
    } else {
        format!("{:.1} s", duration.as_secs_f64())
    }
}

fn job_title(description: &str) -> SharedString {
    match description {
        "timeline" => ui::t("All Repositories").into(),
        "merge_inputs" => ui::t("Load Merge Versions").into(),
        "load_diff_bases" => ui::t("Load comparison revisions").into(),
        "reload_buffer_diff_bases" => ui::t("Refresh comparison revisions").into(),
        "open_commit_buffer" => ui::t("Prepare commit message").into(),
        "load_commit_template_text" => ui::t("Load commit template").into(),
        "schedule_scan" => ui::t("Refresh repository status").into(),
        "log_filter_index" => ui::t("Filter Git history").into(),
        "diff_tree" => ui::t("Compare file trees").into(),
        "diff" => ui::t("Compare revisions").into(),
        "remote_urls" => ui::t("Read remote configuration").into(),
        "spawn_set_index_text_job" => ui::t("Update the index").into(),
        "stage_or_unstage_entries" => ui::t("Update staged files").into(),
        "get_remotes" => ui::t("List remotes").into(),
        "show" => ui::t("Read commit details").into(),
        "paths_changed" => ui::t("Check changed files").into(),
        "head_sha" => ui::t("Read current revision").into(),
        "run_hook" => ui::t("Run Git hook").into(),
        "stash_entries" => ui::t("List stashes").into(),
        "fetch" => ui::t("Fetch").into(),
        "pull" => ui::t("Pull").into(),
        "push" => ui::t("Push").into(),
        "commit" => ui::t("Commit").into(),
        "change_branch" => ui::t("Switch Branch").into(),
        "branches" => ui::t("Branches").into(),
        "worktrees" => ui::t("Worktrees").into(),
        _ => description.replace('_', " ").into(),
    }
}

fn job_status(status: GitJobStatus) -> (&'static str, Color) {
    match status {
        GitJobStatus::Pending => (ui::t("Queued"), Color::Muted),
        GitJobStatus::Running => (ui::t("Running"), Color::Accent),
        GitJobStatus::Finished => (ui::t("Finished"), Color::Default),
        GitJobStatus::Skipped => (ui::t("Skipped"), Color::Muted),
    }
}

impl GitLogPanel {
    pub(super) fn render_console(
        &mut self,
        repository: &Entity<Repository>,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let jobs = repository.read(cx).job_debug_queue().console_entries();
        let updating = jobs
            .iter()
            .any(|job| matches!(job.status, GitJobStatus::Pending | GitJobStatus::Running));
        if self.active && updating && self.console_timer.is_none() {
            self.console_timer = Some(cx.spawn(async move |panel, cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                panel
                    .update(cx, |panel, cx| {
                        panel.console_timer = None;
                        cx.notify();
                    })
                    .log_err();
            }));
        } else if !updating {
            self.console_timer = None;
        }
        let compact = width < px(420.);
        let cell = |text: SharedString, color| {
            Label::new(text)
                .size(LabelSize::Small)
                .color(color)
                .truncate()
        };
        let row = move |name: SharedString,
                        status: SharedString,
                        color: Color,
                        wait: SharedString,
                        run: SharedString| {
            h_flex()
                .w_full()
                .h(rems(1.7))
                .gap_2()
                .px_3()
                .child(div().flex_1().min_w_0().child(cell(name, Color::Default)))
                .child(div().w(rems(5.)).child(cell(status, color)))
                .child(div().w(rems(5.5)).child(cell(wait, Color::Muted)))
                .when(!compact, |row| {
                    row.child(div().w(rems(5.5)).child(cell(run, Color::Muted)))
                })
        };
        v_flex()
            .size_full()
            .when(jobs.is_empty(), |view| {
                view.items_center()
                    .justify_center()
                    .child(Label::new(ui::t("No Git tasks yet")).color(Color::Muted))
            })
            .when(!jobs.is_empty(), |view| {
                view.child(
                    div()
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(row(
                            ui::t("Task").into(),
                            ui::t("Status").into(),
                            Color::Muted,
                            if compact {
                                ui::t("Duration")
                            } else {
                                ui::t("Queue Time")
                            }
                            .into(),
                            ui::t("Run Time").into(),
                        )),
                )
                .child(
                    uniform_list("git-log-console-jobs", jobs.len(), move |range, _, _| {
                        range
                            .filter_map(|index| {
                                let job = jobs.get(index)?;
                                let (status, color) = job_status(job.status);
                                let wait = if compact {
                                    job.queue_time + job.run_time.unwrap_or_default()
                                } else {
                                    job.queue_time
                                };
                                let run = job
                                    .run_time
                                    .map(format_duration)
                                    .unwrap_or_else(|| "—".into());
                                Some(row(
                                    job_title(&job.description),
                                    status.into(),
                                    color,
                                    format_duration(wait).into(),
                                    run.into(),
                                ))
                            })
                            .collect()
                    })
                    .track_scroll(&self.console_scroll)
                    .min_h_0()
                    .flex_1(),
                )
            })
    }

    fn open_worktree(
        workspace: &WeakEntity<Workspace>,
        repository: &Entity<Repository>,
        worktree: &Worktree,
        new_window: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        workspace
            .update(cx, |workspace, cx| {
                let project = workspace.project().read(cx);
                if project.is_via_collab()
                    || project.active_repository(cx).as_ref() != Some(repository)
                    || (!project.is_local() && project.remote_connection_options(cx).is_none())
                    || worktree.is_bare
                    || !repository.read(cx).linked_worktrees().contains(worktree)
                {
                    return;
                }
                if new_window {
                    git_ui_core::worktree_picker::open_worktree_paths_in_new_window(
                        workspace,
                        vec![worktree.path.clone()],
                        window,
                        cx,
                    );
                } else {
                    git_ui_core::worktree_service::handle_switch_worktree(
                        workspace,
                        &zed_actions::SwitchWorktree {
                            path: worktree.path.clone(),
                            display_name: worktree
                                .path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                        },
                        window,
                        Some(DockPosition::Bottom),
                        cx,
                    );
                }
            })
            .log_err();
    }

    pub(super) fn render_worktrees(
        &self,
        repository: &Entity<Repository>,
        width: Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let workspace = self.workspace.clone();
        let available = workspace.upgrade().is_some_and(|workspace| {
            let project = workspace.read(cx).project().read(cx);
            !project.is_via_collab()
                && (project.is_local() || project.remote_connection_options(cx).is_some())
        });
        let repo = repository.read(cx);
        let current = Worktree {
            path: repo.work_directory_abs_path.to_path_buf(),
            ref_name: repo.branch.as_ref().map(|branch| branch.ref_name.clone()),
            sha: repo
                .head_commit
                .as_ref()
                .map(|head| head.sha.clone())
                .unwrap_or_default(),
            is_main: !repo.is_linked_worktree(),
            is_bare: false,
        };
        let worktrees = std::iter::once(current)
            .chain(
                repo.linked_worktrees()
                    .iter()
                    .filter(|worktree| !worktree.is_bare)
                    .cloned(),
            )
            .collect::<Vec<_>>();
        let repository = repository.clone();
        let toolbar = h_flex()
            .h(rems(2.25))
            .px_2()
            .gap_1()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Button::new("git-log-manage-worktrees", ui::t("Open Worktrees"))
                    .start_icon(Icon::new(IconName::GitWorktree).size(IconSize::Small))
                    .label_size(LabelSize::Small)
                    .disabled(!available)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(zed_actions::git::Worktree.boxed_clone(), cx)
                    }),
            )
            .when(self.git_store.read(cx).is_local(), |toolbar| {
                toolbar.child(
                    IconButton::new("git-log-refresh-worktrees", IconName::RefreshTitle)
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Refresh"))
                        .tooltip(Tooltip::text(ui::t("Refresh")))
                        .on_click(cx.listener(|panel, _, _, cx| {
                            if let Some(repository) = panel.git_store.read(cx).active_repository() {
                                repository.update(cx, Repository::refresh_status);
                            }
                        })),
                )
            });
        v_flex().size_full().child(toolbar).child(
            uniform_list("git-log-worktrees", worktrees.len(), move |range, _, cx| {
                range
                    .filter_map(|index| {
                        let worktree = worktrees.get(index)?;
                        let current = index == 0;
                        let path: SharedString =
                            worktree.path.to_string_lossy().into_owned().into();
                        let branch = worktree
                            .ref_name
                            .as_deref()
                            .map(|reference| {
                                reference
                                    .strip_prefix("refs/heads/")
                                    .unwrap_or(reference)
                                    .to_string()
                            })
                            .unwrap_or_else(|| {
                                if worktree.sha.is_empty() {
                                    "HEAD".to_string()
                                } else {
                                    worktree.sha.chars().take(8).collect()
                                }
                            });
                        let action = |new_window| {
                            let worktree = worktree.clone();
                            let workspace = workspace.clone();
                            let repository = repository.clone();
                            let (icon, title) = if new_window {
                                (IconName::ArrowUpRight, ui::t("Open in New Window"))
                            } else {
                                (IconName::ThisWindow, ui::t("Open in This Window"))
                            };
                            IconButton::new((title, index), icon)
                                .icon_size(IconSize::Small)
                                .aria_label(title)
                                .tooltip(Tooltip::text(title))
                                .disabled(!available)
                                .on_click(move |_, window, cx| {
                                    Self::open_worktree(
                                        &workspace,
                                        &repository,
                                        &worktree,
                                        new_window,
                                        window,
                                        cx,
                                    );
                                })
                        };
                        Some(
                            h_flex()
                                .id(("git-log-worktree", index))
                                .w_full()
                                .h(rems(2.2))
                                .px_3()
                                .gap_2()
                                .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
                                .child(
                                    Icon::new(if current {
                                        IconName::Check
                                    } else {
                                        IconName::GitWorktree
                                    })
                                    .size(IconSize::Small)
                                    .color(if current {
                                        Color::Accent
                                    } else {
                                        Color::Muted
                                    }),
                                )
                                .child(
                                    div()
                                        .w(if width < px(520.) {
                                            rems(6.)
                                        } else {
                                            rems(13.)
                                        })
                                        .min_w_0()
                                        .child(
                                            Label::new(branch).size(LabelSize::Small).truncate(),
                                        ),
                                )
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Label::new(path.clone())
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate_start(),
                                    ),
                                )
                                .tooltip(move |_, cx| Tooltip::simple(path.clone(), cx))
                                .when(!current, |row| row.child(action(false)).child(action(true))),
                        )
                    })
                    .collect()
            })
            .track_scroll(&self.worktree_scroll)
            .min_h_0()
            .flex_1(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use project::git_store::job_debug_queue::{CompletedJobStatus, GitJobDebugQueue};

    #[test]
    fn console_excludes_debug_keys_and_does_not_infer_success() {
        let mut queue = GitJobDebugQueue::new();
        queue.add(
            1,
            "write_index",
            Some("WriteIndex(private/file.txt)".into()),
        );
        let entries = queue.console_entries();
        let pending = entries.first().expect("queued operation");
        assert_eq!(pending.description, "write_index");
        assert_eq!(pending.status, GitJobStatus::Pending);
        assert!(pending.run_time.is_none());
        assert!(!format!("{entries:?}").contains("private/file.txt"));

        queue.mark_running(1);
        let entries = queue.console_entries();
        let running = entries.first().expect("started operation");
        assert_eq!(running.status, GitJobStatus::Running);
        assert!(running.run_time.is_some());
        assert!(!format!("{entries:?}").contains("private/file.txt"));

        queue.mark_complete(1, CompletedJobStatus::Finished);
        queue.add(2, "refresh_statuses", None);
        queue.mark_complete(2, CompletedJobStatus::Skipped);
        let entries = queue.console_entries();
        assert_eq!(entries.len(), 2);
        let finished = entries
            .iter()
            .find(|job| job.description == "write_index")
            .expect("finished operation");
        assert_eq!(finished.status, GitJobStatus::Finished);
        assert_eq!(job_status(finished.status).0, ui::t("Finished"));
        assert_eq!(finished.queue_time, running.queue_time);
        assert!(finished.run_time >= running.run_time);
        let skipped = entries
            .iter()
            .find(|job| job.description == "refresh_statuses")
            .expect("skipped operation");
        assert_eq!(skipped.status, GitJobStatus::Skipped);
        assert!(skipped.run_time.is_none());
        assert!(!format!("{entries:?}").contains("private/file.txt"));
    }
}
