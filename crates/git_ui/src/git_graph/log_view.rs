use super::*;
use gpui::FontWeight;
use ui::PopoverMenu;

#[derive(Default)]
pub(super) struct LogView {
    width: Pixels,
    show_details: Option<bool>,
    details_ratio: Option<f32>,
    files_ratio: Option<f32>,
    pub(super) two_rows: bool,
    pub(super) regex: bool,
    pub(super) applied_query: SharedString,
    history: Vec<Oid>,
    cursor: usize,
}

struct DraggedLogDetails;
struct DraggedLogFiles;

impl LogView {
    fn details_width(&self) -> Option<Pixels> {
        let minimum = px(232.);
        let maximum = self.width - px(365.);
        if maximum < minimum || !self.show_details.unwrap_or(self.width >= px(680.)) {
            return None;
        }
        let desired = match self.details_ratio {
            Some(ratio) => self.width * ratio,
            None => (self.width * 0.31).min(px(455.)),
        };
        Some(desired.clamp(minimum, maximum))
    }

    pub(super) fn record(&mut self, sha: Oid) {
        if self.history.get(self.cursor) != Some(&sha) {
            self.history.truncate(self.cursor + 1);
            if self.history.len() >= 100 {
                self.history.remove(0);
            }
            self.cursor = self.history.len();
            self.history.push(sha);
        }
    }
}

impl GitGraph {
    pub(crate) fn set_log_panel_width(&mut self, width: Pixels, cx: &mut Context<Self>) {
        if self.log_view.width != width {
            self.log_view.width = width;
            cx.notify();
        }
    }

    pub(super) fn display_row_height(&self, window: &Window, cx: &App) -> Pixels {
        let height = Self::row_height(window, cx);
        if self.in_log_panel {
            (height - ROW_VERTICAL_PADDING).max(px(22.))
        } else {
            height
        }
    }

    pub(super) fn apply_log_text(&mut self, query: SharedString, cx: &mut Context<Self>) {
        self.log_view.applied_query = query.clone();
        self.set_log_text_filter(
            query,
            self.search_state.case_sensitive,
            self.log_view.regex,
            cx,
        );
        cx.notify();
    }

    fn clear_all_log_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_view.applied_query = SharedString::default();
        self.clear_log_search(window, cx);
        self.clear_metadata_filters(cx);
        self.set_log_filter(LogSource::All, cx);
    }

    fn navigate_log(&mut self, sha: Oid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(repo) = self.get_repository(cx)
            && let Some(index) = self.row_for_sha(repo.read(cx), sha)
            && self
                .graph_data
                .commits
                .get(index)
                .is_some_and(|row| row.data.sha == sha)
        {
            self.select_entry(index, ScrollStrategy::Nearest, cx);
        } else {
            self.reveal_log_commit(sha, window, cx);
        }
        window.focus(
            &self.table_interaction_state.read(cx).focus_handle.clone(),
            cx,
        );
    }

    fn log_view_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let graph = cx.weak_entity();
        PopoverMenu::new("log-view-menu")
            .anchor(Anchor::TopRight)
            .trigger_with_tooltip(
                IconButton::new("log-view-settings", IconName::Eye)
                    .aria_label(ui::t("View Options"))
                    .icon_size(IconSize::Small),
                Tooltip::text(ui::t("View Options")),
            )
            .menu(move |window, cx| {
                let graph = graph.upgrade()?;
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let view = graph.read(cx);
                    menu = menu.header(ui::t("Columns"));
                    for (index, label) in [
                        (REFS_COLUMN_INDEX, ui::t("Refs")),
                        (GRAPH_COLUMN_INDEX, ui::t("Graph")),
                        (3, ui::t("Date")),
                        (4, ui::t("Author")),
                        (5, ui::t("Commit SHA")),
                    ] {
                        let graph = graph.downgrade();
                        menu = menu.toggleable_entry(
                            label,
                            view.is_column_visible(index),
                            IconPosition::Start,
                            None,
                            move |_, cx| {
                                graph
                                    .update(cx, |this, cx| {
                                        this.toggle_column_visibility(index, cx);
                                        cx.notify();
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu = menu.separator().header(ui::t("Sort By"));
                    for (order, label) in [
                        (LogOrder::DateOrder, ui::t("Commit Date")),
                        (LogOrder::AuthorDateOrder, ui::t("Author Date")),
                        (LogOrder::TopoOrder, ui::t("Topological Order")),
                    ] {
                        let graph = graph.downgrade();
                        menu = menu.toggleable_entry(
                            label,
                            view.log_order == order,
                            IconPosition::Start,
                            None,
                            move |_, cx| {
                                graph
                                    .update(cx, |this, cx| {
                                        if this.log_order != order {
                                            this.log_order = order;
                                            this.invalidate_state(cx);
                                            this.commit_count_and_loading_state(cx);
                                            if let Some(sha) = this.pending_select_sha {
                                                this.select_commit_by_sha(sha, cx);
                                            }
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn log_tools(&self, available: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self.log_view.details_width().is_some();
        let details_title = if visible {
            ui::t("Hide Commit Details")
        } else {
            ui::t("Show Commit Details")
        };
        let filtered = self.filters.active() || self.log_source != LogSource::All;
        let mut tools = h_flex().flex_shrink_0().gap_0p5();
        if available >= px(550.) {
            for (offset, icon, label) in [
                (-1, IconName::ArrowLeft, ui::t("Back")),
                (1, IconName::ArrowRight, ui::t("Forward")),
            ] {
                let index = self
                    .log_view
                    .cursor
                    .checked_add_signed(offset)
                    .filter(|i| *i < self.log_view.history.len());
                tools = tools.child(
                    IconButton::new(label, icon)
                        .icon_size(IconSize::Small)
                        .aria_label(label)
                        .tooltip(Tooltip::text(label))
                        .disabled(index.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(index) = index
                                && let Some(sha) = this.log_view.history.get(index).copied()
                            {
                                this.log_view.cursor = index;
                                this.navigate_log(sha, window, cx);
                            }
                        })),
                );
            }
        }
        tools
            .when(filtered, |bar| {
                bar.child(
                    IconButton::new("log-clear-filters", IconName::ListX)
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Clear All Filters"))
                        .tooltip(Tooltip::text(ui::t("Clear All Filters")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_all_log_filters(window, cx)
                        })),
                )
            })
            .child(
                IconButton::new("log-refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(repository) = this.get_repository(cx) {
                            repository.update(cx, |repo, cx| {
                                repo.refresh_history(this.log_source.clone(), this.log_order, cx)
                            });
                        }
                    })),
            )
            .child(self.log_view_menu(cx))
            .when(self.log_view.width >= px(597.), |bar| {
                bar.child(
                    IconButton::new(
                        "log-toggle-details",
                        if visible {
                            IconName::PanelRightClose
                        } else {
                            IconName::PanelRightOpen
                        },
                    )
                    .icon_size(IconSize::Small)
                    .aria_label(details_title)
                    .tooltip(Tooltip::text(details_title))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.log_view.show_details = Some(!visible);
                        cx.notify();
                    })),
                )
            })
    }

    fn render_log_ref(
        &self,
        commit: &CommitEntry,
        index: usize,
        repository: &Repository,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.is_refs_column_visible() {
            return None;
        }
        let mut refs = commit.data.ref_names.clone();
        let head = repository
            .branch
            .as_ref()
            .map(|branch| SharedString::from(branch.name().to_owned()));
        Self::prioritize_head_ref(&mut refs, &head);
        let primary = refs.first()?.clone();
        let label = Self::ref_name_from_decoration(&primary).unwrap_or_else(|| primary.clone());
        let current = primary.as_str() == "HEAD" || Self::is_head_ref(&primary, &head);
        let tag = primary.starts_with("tag: ");
        let color = if current {
            Color::Warning
        } else if tag {
            Color::Accent
        } else if repository
            .branch_list
            .iter()
            .any(|branch| branch.is_remote() && branch.name() == label.as_str())
        {
            Color::Custom(cx.theme().accents().color_for_index(3))
        } else {
            Color::Success
        };
        let names = refs
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Some(
            h_flex()
                .gap_0p5()
                .min_w_0()
                .id(("log-ref", index))
                .max_w(relative(0.43))
                .overflow_hidden()
                .child(
                    Icon::new(if tag {
                        IconName::Bookmark
                    } else {
                        IconName::GitBranch
                    })
                    .size(IconSize::XSmall)
                    .color(color),
                )
                .child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
                .when(refs.len() > 1, |row| {
                    row.child(
                        Label::new(format!("+{}", refs.len() - 1))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                })
                .tooltip(move |_, cx| Tooltip::simple(names.clone(), cx))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if refs.len() > 1 {
                            this.deploy_hidden_refs_context_menu(
                                event.position,
                                index,
                                refs.clone(),
                                window,
                                cx,
                            );
                        } else {
                            this.deploy_ref_context_menu(
                                event.position,
                                index,
                                primary.clone(),
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .into_any_element(),
        )
    }

    fn render_log_rows(
        &mut self,
        range: Range<usize>,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(repository) = self.get_repository(cx) else {
            return Vec::new();
        };
        let height = self.display_row_height(window, cx);
        let table_focus = self.table_interaction_state.read(cx).focus_handle.clone();
        let focused = self.focus_handle.is_focused(window) || table_focus.is_focused(window);
        let date_style = GitGraphSettings::get_global(cx).date_style;
        let show_hash = self.is_column_visible(5);
        let space = width
            - if show_hash {
                window.rem_size() * 5.
            } else {
                px(0.)
            };
        let date_width = (self.is_column_visible(3) && space > window.rem_size() * 29.)
            .then(|| window.rem_size() * 9.6);
        let author_width = (self.is_column_visible(4) && space > window.rem_size() * 17.)
            .then(|| (space * 0.17).clamp(window.rem_size() * 4.2, window.rem_size() * 9.));
        let prefetch = range.start.saturating_sub(24)
            ..range
                .end
                .saturating_add(24)
                .min(self.graph_data.commits.len());
        repository.update(cx, |repo, cx| {
            for commit in self.graph_data.commits.get(prefetch).unwrap_or_default() {
                repo.fetch_commit_data(commit.data.sha, false, cx);
            }
        });
        range
            .filter_map(|index| {
                let commit = self.graph_data.commits.get(index)?;
                let sha = commit.data.sha;
                let selected = self.selected_entry_idx == Some(index)
                    || self
                        .context_menu
                        .as_ref()
                        .and_then(|menu| menu.target_entry_index)
                        == Some(index);
                let hovered = self.hovered_entry_idx == Some(index);
                let data = repository.update(cx, |repo, cx| {
                    repo.fetch_commit_data(sha, false, cx).clone()
                });
                let (subject, author, email, date) = match &data {
                    CommitDataState::Loaded(commit) => (
                        commit.subject.clone(),
                        commit.author_name.clone(),
                        commit.author_email.clone(),
                        format_timestamp(commit.commit_timestamp, date_style, cx),
                    ),
                    _ => (
                        ui::t("Loading…").into(),
                        SharedString::default(),
                        SharedString::default(),
                        String::new(),
                    ),
                };
                let title = subject.clone();
                let reference = self.render_log_ref(commit, index, repository.read(cx), cx);
                let focus = table_focus.clone();
                let by_me = self
                    .filters
                    .index
                    .as_ref()
                    .and_then(|index| index.email.as_ref())
                    .is_some_and(|user| !email.is_empty() && email.eq_ignore_ascii_case(user));
                let query = self.log_view.applied_query.as_str();
                let highlight = if self.log_view.regex || query.is_empty() {
                    Vec::new()
                } else if self.search_state.case_sensitive {
                    subject
                        .match_indices(query)
                        .map(|(start, matched)| start..start + matched.len())
                        .collect()
                } else {
                    subject
                        .to_lowercase()
                        .match_indices(&query.to_lowercase())
                        .filter_map(|(start, matched)| {
                            let range = start..start + matched.len();
                            subject.get(range.clone()).is_some().then_some(range)
                        })
                        .collect()
                };
                let author_title = format!("{author} <{email}>");
                Some(
                    h_flex()
                        .id(("log-commit", index))
                        .debug_selector(move || format!("log-commit-{index}"))
                        .h(height)
                        .w_full()
                        .gap_2()
                        .pr_2()
                        .overflow_hidden()
                        .when(selected, |row| {
                            row.bg(if focused {
                                cx.theme().colors().element_selected
                            } else {
                                cx.theme().colors().element_hover
                            })
                        })
                        .when(hovered && !selected, |row| {
                            row.bg(cx.theme().colors().element_hover.opacity(0.6))
                        })
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .id(("log-subject", index))
                                        .min_w_0()
                                        .flex_1()
                                        .overflow_hidden()
                                        .child(
                                            HighlightedLabel::from_ranges(subject, highlight)
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        )
                                        .tooltip(move |_, cx| Tooltip::simple(title.clone(), cx)),
                                )
                                .children(reference),
                        )
                        .when_some(author_width, |row, width| {
                            row.child(
                                div()
                                    .id(("log-author-cell", index))
                                    .w(width)
                                    .overflow_hidden()
                                    .flex_shrink_0()
                                    .child(
                                        Label::new(author)
                                            .size(LabelSize::Small)
                                            .when(by_me, |label| label.weight(FontWeight::SEMIBOLD))
                                            .truncate(),
                                    )
                                    .tooltip(move |_, cx| {
                                        Tooltip::simple(author_title.clone(), cx)
                                    }),
                            )
                        })
                        .when_some(date_width, |row, width| {
                            row.child(
                                div().w(width).overflow_hidden().flex_shrink_0().child(
                                    Label::new(date)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            )
                        })
                        .when(show_hash, |row| {
                            row.child(
                                Label::new(sha.display_short())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .buffer_font(cx),
                            )
                        })
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.hovered_entry_idx = Some(index);
                            } else if this.hovered_entry_idx == Some(index) {
                                this.hovered_entry_idx = None;
                            }
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |this, event, window, cx| {
                            this.handle_entry_click(
                                index,
                                event,
                                ScrollStrategy::Nearest,
                                Some(&focus),
                                window,
                                cx,
                            )
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event, window, cx| {
                                this.handle_entry_secondary_mouse_down(index, event, window, cx)
                            }),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn log_commit_list(
        &self,
        count: usize,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = self.table_interaction_state.read(cx);
        let scroll = state.scroll_handle.clone();
        let focus = state.focus_handle.clone();
        let graph_width = if self.is_graph_column_visible() {
            let lanes = self.graph_data.max_lanes.max(1);
            (LEFT_PADDING + LANE_WIDTH * lanes as f32 + px(4.)).min(width * 0.25)
        } else {
            px(5.)
        };
        h_flex()
            .size_full()
            .overflow_hidden()
            .when(self.is_graph_column_visible(), |row| {
                row.child(
                    self.with_graph_row_interactions(div().id("log-graph"), cx)
                        .h_full()
                        .w(graph_width)
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(self.render_graph_canvas(window, cx)),
                )
            })
            .child(
                div()
                    .id("log-commit-table")
                    .track_focus(&focus)
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .when(!self.is_graph_column_visible(), |list| list.pl_1())
                    .child(
                        uniform_list(
                            "git-log-commits",
                            count,
                            cx.processor(move |this, range, window, cx| {
                                this.render_log_rows(range, width - graph_width, window, cx)
                            }),
                        )
                        .size_full()
                        .track_scroll(&scroll),
                    )
                    .vertical_scrollbar_for(&scroll, window, cx),
            )
    }

    fn log_placeholder(label: &'static str) -> AnyElement {
        h_flex()
            .size_full()
            .px_2()
            .justify_center()
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .text_center(),
            )
            .into_any_element()
    }

    fn log_metadata(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let commit = &self.graph_data.commits.get(index)?.data;
        let repository = self.get_repository(cx)?;
        let sha = commit.sha;
        let CommitDataState::Loaded(data) = repository.update(cx, |repo, cx| {
            repo.fetch_commit_data(sha, false, cx).clone()
        }) else {
            return Some(Self::log_placeholder(ui::t("Loading…")));
        };
        let author = data.author_name.clone();
        let email = data.author_email.clone();
        let title = format!("{author} <{email}>");
        let date = format_timestamp(data.commit_timestamp, GitDateStyle::Absolute, cx);
        let mut contents = v_flex()
            .id("log-commit-metadata")
            .debug_selector(|| "log-commit-metadata".into())
            .size_full()
            .px_2()
            .py_1()
            .gap_1()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .gap_1()
                    .w_full()
                    .overflow_hidden()
                    .flex_shrink_0()
                    .child(
                        Button::new("log-details-sha", sha.display_short())
                            .label_size(LabelSize::Small)
                            .color(Color::Accent)
                            .tooltip(move |_, cx| {
                                Tooltip::with_meta(
                                    ui::t("Copy Commit SHA"),
                                    None,
                                    sha.to_string(),
                                    cx,
                                )
                            })
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(sha.to_string()))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .id("log-author-email")
                            .overflow_hidden()
                            .child(
                                Label::new(author)
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD)
                                    .truncate(),
                            )
                            .tooltip(move |_, cx| {
                                Tooltip::with_meta(ui::t("Copy Email"), None, title.clone(), cx)
                            })
                            .when(!email.is_empty(), |cell| {
                                cell.cursor_pointer().on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        email.to_string(),
                                    ))
                                })
                            }),
                    )
                    .child(
                        Label::new(date)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .flex_shrink_0(),
                    ),
            )
            .when_some(self.selected_commit_message.as_ref(), |content, message| {
                content.track_scroll(&message.scroll_handle).child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .text_sm()
                        .child(MarkdownElement::new(
                            message.message.clone(),
                            editor::hover_markdown_style(window, cx),
                        )),
                )
            })
            .when(!commit.ref_names.is_empty(), |content| {
                content.child(
                    Label::new(
                        commit
                            .ref_names
                            .iter()
                            .map(|name| name.as_str())
                            .collect::<Vec<_>>()
                            .join(" · "),
                    )
                    .size(LabelSize::Small)
                    .color(Color::Accent),
                )
            });
        if !commit.parents.is_empty() {
            contents = contents.child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Label::new(ui::t("Parents"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .children(commit.parents.iter().copied().enumerate().map(
                        |(parent_index, parent)| {
                            Button::new(("log-parent", parent_index), parent.display_short())
                                .label_size(LabelSize::Small)
                                .color(Color::Accent)
                                .tooltip(move |_, cx| {
                                    Tooltip::with_meta(
                                        ui::t("Go to Parent Commit"),
                                        None,
                                        parent.to_string(),
                                        cx,
                                    )
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate_log(parent, window, cx)
                                }))
                        },
                    )),
            );
        }
        Some(contents.into_any_element())
    }

    fn log_files(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let selected = self
            .selected_entry_idx
            .and_then(|idx| self.graph_data.commits.get(idx));
        let tree = self.changed_files_view_mode.is_tree();
        let toggle = if tree {
            ui::t("Show Flat View")
        } else {
            ui::t("Show Tree View")
        };
        let mut toolbar = h_flex()
            .h(window.rem_size() * 2.25 + px(1.))
            .w_full()
            .flex_shrink_0()
            .gap_0p5()
            .px_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("log-show-diff", IconName::FileDiff)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("View Diff"))
                    .tooltip(Tooltip::text(ui::t("View Diff")))
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_selected_commit_view(window, cx)
                    })),
            )
            .child(
                IconButton::new("log-file-tree", IconName::ListTree)
                    .icon_size(IconSize::Small)
                    .toggle_state(tree)
                    .aria_label(toggle)
                    .tooltip(Tooltip::text(toggle))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_changed_files_view(&ToggleChangedFilesView, window, cx)
                    })),
            );
        if let Some(diff) = self
            .selected_commit_diff
            .as_ref()
            .filter(|_| selected.is_some())
        {
            let count = diff.files.len();
            let (added, removed) = self.selected_commit_diff_stats.unwrap_or_default();
            toolbar = toolbar
                .child(
                    div().flex_1().overflow_hidden().child(
                        Label::new(if ui::is_chinese() {
                            format!("{count} 个文件")
                        } else {
                            format!(
                                "{count} {}",
                                if count == 1 {
                                    ui::t("File")
                                } else {
                                    ui::t("Files")
                                }
                            )
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                    ),
                )
                .child(DiffStat::new("log-stat", added, removed));
            if tree && count > 0 {
                let expand = self
                    .changed_files_expanded_dirs
                    .values()
                    .any(|expanded| !expanded);
                let title = if expand {
                    ui::t("Expand All")
                } else {
                    ui::t("Collapse All")
                };
                toolbar = toolbar.child(
                    IconButton::new(
                        "log-collapse-files",
                        if expand {
                            IconName::ChevronDownUp
                        } else {
                            IconName::ListCollapse
                        },
                    )
                    .aria_label(title)
                    .tooltip(Tooltip::text(title))
                    .icon_size(IconSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.changed_files_expanded_dirs.clear();
                        if !expand && let Some(diff) = &this.selected_commit_diff {
                            for file in &diff.files {
                                let mut path = file.path.parent();
                                while let Some(parent) = path {
                                    this.changed_files_expanded_dirs
                                        .insert(RepoPath::from_rel_path(parent), false);
                                    path = parent.parent();
                                }
                            }
                        }
                        this.changed_files_scroll_handle
                            .scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    })),
                );
            }
        }
        let files = match (
            selected,
            self.get_repository(cx),
            &self.selected_commit_diff,
        ) {
            (None, _, _) => Self::log_placeholder(ui::t("Select a commit to see changes")),
            (_, _, _) if self.diff_failed => h_flex()
                .size_full()
                .justify_center()
                .gap_1()
                .child(
                    Label::new(ui::t("Could not load changes"))
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
                .child(
                    Button::new("retry-log-diff", ui::t("Retry")).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(index) = this.selected_entry_idx {
                                this.clear_selection();
                                this.select_entry(index, ScrollStrategy::Nearest, cx);
                            }
                        },
                    )),
                )
                .into_any_element(),
            (_, _, Some(diff)) if diff.is_shallow_boundary => {
                Self::log_placeholder(ui::t("Shallow clone boundary"))
            }
            (_, _, Some(diff)) if diff.files.is_empty() => {
                Self::log_placeholder(ui::t("No changes"))
            }
            (Some(entry), Some(repository), Some(_)) => self.render_changed_files(
                entry.data.sha.to_string().into(),
                &repository,
                window,
                cx,
            ),
            _ => Self::log_placeholder(ui::t("Loading…")),
        };
        v_flex()
            .size_full()
            .overflow_hidden()
            .child(toolbar)
            .child(files)
            .into_any_element()
    }

    fn log_details(
        &self,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let files_ratio = self.log_view.files_ratio.unwrap_or(0.59);
        let metadata = self
            .selected_entry_idx
            .and_then(|index| self.log_metadata(index, window, cx))
            .unwrap_or_else(|| Self::log_placeholder(ui::t("Commit Details")));
        let line = cx.theme().colors().border_variant;
        let highlight = cx.theme().colors().border_focused;
        v_flex()
            .relative()
            .w(width)
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(line)
            .overflow_hidden()
            .child(
                div()
                    .h(relative(files_ratio))
                    .w_full()
                    .min_h_0()
                    .overflow_hidden()
                    .child(self.log_files(window, cx)),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(line)
                    .overflow_hidden()
                    .child(metadata),
            )
            .child(
                div()
                    .id("log-files-divider")
                    .debug_selector(|| "log-files-divider".into())
                    .absolute()
                    .top(relative(files_ratio))
                    .mt_neg_1()
                    .w_full()
                    .h(px(8.))
                    .cursor_row_resize()
                    .block_mouse_except_scroll()
                    .group("log-files-divider")
                    .child(
                        div()
                            .mt(px(3.))
                            .h(px(2.))
                            .w_full()
                            .group_hover("log-files-divider", |line| line.bg(highlight)),
                    )
                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                        if event.click_count() == 2 {
                            this.log_view.files_ratio = None;
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }))
                    .on_drag(DraggedLogFiles, |_, _, _, cx| cx.new(|_| Empty)),
            )
            .on_drag_move::<DraggedLogFiles>(cx.listener(
                |this, event: &DragMoveEvent<DraggedLogFiles>, _, cx| {
                    let height = event.bounds.size.height;
                    if height > px(0.) {
                        this.log_view.files_ratio = Some(
                            ((event.event.position.y - event.bounds.top()) / height)
                                .clamp(0.25, 0.84),
                        );
                        cx.notify();
                    }
                },
            ))
            .on_drop::<DraggedLogFiles>(|_, _, _| {})
            .into_any_element()
    }

    pub(super) fn render_log_view(
        &mut self,
        count: usize,
        loading: bool,
        failed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let details_width = self.log_view.details_width();
        let width = self.log_view.width - details_width.unwrap_or_default();
        let is_remote = !self.git_store.read(cx).is_local();
        self.log_view.two_rows = width < window.rem_size() * 28.
            || (is_remote && !matches!(self.search_state.state, QueryState::Empty));
        let compact = width < window.rem_size() * 49.;
        let mut top = h_flex()
            .w_full()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(self.render_search_bar(compact, cx)),
            );
        if !self.log_view.two_rows {
            top = top.child(self.log_tools(width, cx));
        }
        let content = if count == 0 {
            let label = if self.filters.failed && self.filters.active() {
                if self.filters.regex_active() {
                    ui::t("Could not apply filters. Check the regular expression.")
                } else {
                    ui::t("Could not load commit details. Clear the filter and retry.")
                }
            } else if failed {
                ui::t("Could not load Git history")
            } else if loading {
                ui::t("Loading…")
            } else if self.filters.active() {
                ui::t("No commits match these filters")
            } else {
                ui::t("No commits found")
            };
            h_flex()
                .size_full()
                .px_2()
                .justify_center()
                .gap_1()
                .flex_wrap()
                .when(loading && !failed, |row| {
                    row.child(self.render_loading_spinner(cx))
                })
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .when(!loading && self.filters.active(), |row| {
                    row.child(
                        Button::new("reset-empty-log", ui::t("Clear All Filters"))
                            .color(Color::Accent)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_all_log_filters(window, cx)
                            })),
                    )
                })
                .into_any_element()
        } else {
            self.log_commit_list(count, width, window, cx)
                .into_any_element()
        };
        let highlight = cx.theme().colors().border_focused;
        h_flex()
            .size_full()
            .relative()
            .overflow_hidden()
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(top)
                    .when(self.log_view.two_rows, |view| {
                        view.child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .px_1()
                                .border_b_1()
                                .border_color(cx.theme().colors().border_variant)
                                .child(self.render_log_filters(true, cx))
                                .child(self.log_tools(width, cx)),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(content),
                    ),
            )
            .when_some(details_width, |view, details_width| {
                view.child(self.log_details(details_width, window, cx))
                    .child(
                        div()
                            .id("log-details-divider")
                            .debug_selector(|| "log-details-divider".into())
                            .absolute()
                            .right(details_width - px(4.))
                            .w(px(8.))
                            .h_full()
                            .cursor_col_resize()
                            .block_mouse_except_scroll()
                            .group("log-details-divider")
                            .child(
                                div()
                                    .ml(px(3.))
                                    .w(px(2.))
                                    .h_full()
                                    .group_hover("log-details-divider", |line| line.bg(highlight)),
                            )
                            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                if event.click_count() == 2 {
                                    this.log_view.details_ratio = None;
                                    cx.notify();
                                }
                                cx.stop_propagation();
                            }))
                            .on_drag(DraggedLogDetails, |_, _, _, cx| cx.new(|_| Empty)),
                    )
            })
            .on_drag_move::<DraggedLogDetails>(cx.listener(
                |this, event: &DragMoveEvent<DraggedLogDetails>, _, cx| {
                    let width = event.bounds.size.width;
                    if width > px(0.) {
                        this.log_view.details_ratio = Some(
                            ((event.bounds.right() - event.event.position.x) / width).clamp(0., 1.),
                        );
                        cx.notify();
                    }
                },
            ))
            .on_drop::<DraggedLogDetails>(|_, _, _| {})
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_size_protects_the_log_at_small_widths() {
        let mut view = LogView {
            width: px(1200.),
            ..Default::default()
        };
        assert_eq!(view.details_width(), Some(px(372.)));
        view.details_ratio = Some(0.99);
        assert_eq!(view.details_width(), Some(px(835.)));
        view.width = px(600.);
        assert_eq!(view.details_width(), None);
        view.show_details = Some(true);
        assert_eq!(view.details_width(), Some(px(235.)));
        view.width = px(350.);
        assert_eq!(view.details_width(), None);
        view.width = px(1400.);
        view.show_details = Some(false);
        assert_eq!(view.details_width(), None);
    }

    #[test]
    fn navigating_from_an_older_selection_discards_the_forward_history() {
        let mut view = LogView::default();
        let [first, second, third, fourth] =
            [1, 2, 3, 4].map(|byte| Oid::from_bytes(&[byte; 20]).expect("object id"));
        for sha in [first, second, second, third] {
            view.record(sha);
        }
        assert_eq!(view.cursor, 2);
        view.cursor = 1;
        view.record(second);
        assert_eq!(view.history, vec![first, second, third]);
        view.record(fourth);
        assert_eq!(view.history, vec![first, second, fourth]);
    }
}
