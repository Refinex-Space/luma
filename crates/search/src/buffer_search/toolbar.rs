use super::*;
use gpui::{Action, AnyElement, Div};
use ui::{ContextMenu, PopoverMenu};
use zed_actions::search::OpenFindInFiles;

impl BufferSearchBar {
    pub(super) fn open_in_files(&self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(
            Box::new(OpenFindInFiles {
                query: self.query(cx),
                replacement: replace.then(|| self.replacement(cx)),
                whole_word: self.search_options.contains(SearchOptions::WHOLE_WORD),
                regex: self.search_options.contains(SearchOptions::REGEX),
                case_sensitive: self.search_options.contains(SearchOptions::CASE_SENSITIVE),
                preserve_case: self.preserve_case,
                ..Default::default()
            }),
            cx,
        );
    }

    pub(super) fn render_fields(
        &self,
        diff_controls: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let supported = self.supported_options(cx);
        let replace = supported.replacement && self.replace_enabled;
        let has_matches = self.active_match_index.is_some();
        let missing_selection = self.selection_missing(cx);
        let invalid = self.query_error.is_some() || missing_selection;
        let has_text = !self.query_editor.read(cx).is_empty(cx);
        let matches = self
            .active_searchable_item
            .as_ref()
            .and_then(|item| self.searchable_items_with_matches.get(&item.downgrade()))
            .map_or(0, |(matches, _)| matches.len());
        let (status, color) = if missing_selection {
            (ui::t("No selection").to_owned(), Color::Warning)
        } else if self.query_error.is_some() {
            (ui::t("Invalid regex").to_owned(), Color::Error)
        } else if !has_text {
            (String::new(), Color::Muted)
        } else if self.pending_search.is_some() {
            (ui::t("Searching…").to_owned(), Color::Muted)
        } else if let Some(index) = self.active_match_index {
            (format!("{} / {matches}", index + 1), Color::Default)
        } else {
            (ui::t("No matches").to_owned(), Color::Error)
        };
        let query_focus = self.query_editor.focus_handle(cx);
        let border = if invalid {
            color.color(cx)
        } else if query_focus.is_focused(window) {
            cx.theme().colors().border_focused
        } else {
            cx.theme().colors().border
        };
        let mut input = if supported.find_in_results {
            filter_search_results_input(border, |field| field.flex_1(), cx)
        } else {
            input_base_styles(border, |field| field.flex_1()).pl_1()
        };
        input = input
            .debug_selector(|| "inline-find-field".into())
            .min_w_0()
            .min_h_7()
            .gap_0p5()
            .child(self.history_menu(false, cx))
            .child(div().flex_1().min_w_0().py_0p5().child(render_text_input(
                &self.query_editor,
                None,
                cx,
            )))
            .when(has_text, |field| field.child(self.clear_button(false, cx)))
            .child(self.newline_button(false, cx));
        for (available, option) in [
            (supported.case, SearchOption::CaseSensitive),
            (supported.word, SearchOption::WholeWord),
            (supported.regex, SearchOption::Regex),
        ] {
            if available {
                input = input.child(option.as_button(
                    self.search_options,
                    SearchSource::BufferSearchBar(cx),
                    query_focus.clone(),
                ));
            }
        }

        let mode = if replace {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let field = field_group()
            .children(diff_controls)
            .when(supported.replacement, |group| {
                group.child(
                    small_button("buffer-search-mode", mode, ui::t("Toggle Replace"))
                        .aria_expanded(replace)
                        .tooltip(Tooltip::for_action_title_in(
                            ui::t("Toggle Replace"),
                            &ToggleReplace,
                            &query_focus,
                        ))
                        .on_click(cx.listener(|bar, _, window, cx| {
                            bar.toggle_replace(&ToggleReplace, window, cx);
                        })),
                )
            })
            .child(input);

        let mut actions = action_group()
            .debug_selector(|| "inline-find-controls".into())
            .child(
                div().flex_1().min_w_0().pl_1().overflow_hidden().child(
                    Label::new(status)
                        .size(LabelSize::Small)
                        .color(color)
                        .truncate(),
                ),
            );
        if !supported.find_in_results {
            actions = actions
                .child(render_local_action_button(
                    "buffer-search-nav",
                    IconName::ArrowUp,
                    (!has_matches).then_some(ActionButtonState::Disabled),
                    ui::t("Select Previous Match"),
                    &SelectPreviousMatch,
                    query_focus.clone(),
                    cx,
                    Self::select_prev_match,
                ))
                .child(render_local_action_button(
                    "buffer-search-nav",
                    IconName::ArrowDown,
                    (!has_matches).then_some(ActionButtonState::Disabled),
                    ui::t("Select Next Match"),
                    &SelectNextMatch,
                    query_focus.clone(),
                    cx,
                    Self::select_next_match,
                ))
                .child(separator(cx))
                .when(supported.selection, |group| {
                    group.child(
                        small_button(
                            "buffer-search-selection",
                            IconName::Quote,
                            ui::t("Toggle Search Selection"),
                        )
                        .toggle_state(self.selection_search_enabled.is_some())
                        .tooltip(Tooltip::for_action_title_in(
                            ui::t("Toggle Search Selection"),
                            &ToggleSelection,
                            &query_focus,
                        ))
                        .on_click(cx.listener(|bar, _, window, cx| {
                            bar.toggle_selection(&ToggleSelection, window, cx);
                            window.focus(&bar.query_editor.focus_handle(cx), cx);
                        })),
                    )
                })
                .when(supported.select_all, |group| {
                    group.child(render_local_action_button(
                        "buffer-search-select",
                        IconName::SelectAll,
                        (!has_matches).then_some(ActionButtonState::Disabled),
                        ui::t("Select All Matches"),
                        &SelectAllMatches,
                        query_focus.clone(),
                        cx,
                        Self::select_all_matches,
                    ))
                })
                .when(self.active_editor(cx).is_some(), |group| {
                    group.child(
                        small_button(
                            "buffer-search-in-files",
                            IconName::FolderSearch,
                            ui::t("Find in Files"),
                        )
                        .on_click(cx.listener(|bar, _, window, cx| {
                            bar.open_in_files(bar.replace_enabled, window, cx);
                        })),
                    )
                });
        }
        let search_line = row()
            .child(field)
            .child(actions.child(render_local_action_button(
                "buffer-search-close",
                IconName::Close,
                None,
                ui::t("Close Search Bar"),
                &Dismiss,
                query_focus,
                cx,
                Self::dismiss,
            )));

        let has_selection = self.selection_search_enabled.is_some() && !missing_selection;
        let read_only = self.read_only(cx);
        let excluded = self.excluded_matches.len();
        let show_status = read_only || has_selection || self.query_error.is_some() || excluded > 0;
        v_flex()
            .w_full()
            .gap_1()
            .child(search_line)
            .when(replace, |this| {
                this.child(self.replace_row(matches, window, cx))
            })
            .when(show_status, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_x_3()
                        .pl_1()
                        .when(read_only, |row| {
                            row.child(
                                Icon::new(IconName::Lock)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(ui::t("Read-only"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .when(has_selection, |row| {
                            row.child(
                                Label::new(ui::t("In Selections"))
                                    .size(LabelSize::Small)
                                    .color(Color::Accent),
                            )
                        })
                        .when(excluded > 0, |row| {
                            row.child(
                                Label::new(
                                    ui::t("{} excluded").replace("{}", &excluded.to_string()),
                                )
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .child(
                                Button::new("include-excluded", ui::t("Include all"))
                                    .size(ButtonSize::Compact)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|bar, _, _, cx| {
                                        bar.clear_exclusions(cx);
                                        cx.notify();
                                    })),
                            )
                        })
                        .when_some(self.query_error.as_ref(), |row, error| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .id("inline-search-error")
                                    .tooltip(Tooltip::text(error.clone()))
                                    .child(
                                        Label::new(
                                            error.lines().last().unwrap_or_default().to_owned(),
                                        )
                                        .size(LabelSize::Small)
                                        .color(Color::Error)
                                        .truncate(),
                                    ),
                            )
                        }),
                )
            })
    }

    fn replace_row(
        &self,
        matches: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus = self.replacement_editor.focus_handle(cx);
        let regex = self.search_options.contains(SearchOptions::REGEX);
        let can_replace = self.can_replace(cx);
        let current = self.active_range();
        let excluded = current
            .as_ref()
            .is_some_and(|range| self.excluded_matches.contains(range));
        let border = if focus.is_focused(window) {
            cx.theme().colors().border_focused
        } else {
            cx.theme().colors().border
        };
        let input = input_base_styles(border, |field| field.flex_1())
            .debug_selector(|| "inline-replace-field".into())
            .pl_1()
            .min_w_0()
            .min_h_7()
            .gap_0p5()
            .child(self.history_menu(true, cx))
            .child(div().flex_1().min_w_0().py_0p5().child(render_text_input(
                &self.replacement_editor,
                None,
                cx,
            )))
            .when(!self.replacement_editor.read(cx).is_empty(cx), |input| {
                input.child(self.clear_button(true, cx))
            })
            .child(self.newline_button(true, cx))
            .child(
                small_button(
                    "preserve-case",
                    IconName::CaseSensitive,
                    ui::t("Preserve case"),
                )
                .disabled(regex)
                .toggle_state(self.preserve_case && !regex)
                .on_click(cx.listener(|bar, _, window, cx| {
                    bar.preserve_case = !bar.preserve_case;
                    bar.focus_replace(window, cx);
                })),
            );
        let exclude_label = if excluded {
            ui::t("Include")
        } else {
            ui::t("Exclude")
        };
        let actions = action_group()
            .debug_selector(|| "inline-replace-controls".into())
            .flex_wrap()
            .child(self.replace_button(
                IconName::ReplaceNext,
                ui::t("Replace"),
                ui::t("Replace Next Match"),
                &ReplaceNext,
                can_replace && !excluded,
                Self::replace_next,
                cx,
            ))
            .child(self.replace_button(
                IconName::ReplaceAll,
                ui::t("Replace all"),
                ui::t("Replace All Matches"),
                &ReplaceAll,
                can_replace && self.excluded_matches.len() < matches,
                Self::replace_all,
                cx,
            ))
            .child(
                Button::new("toggle-excluded", exclude_label)
                    .label_size(LabelSize::Small)
                    .disabled(!can_replace || current.is_none())
                    .tooltip(Tooltip::for_action_title_in(
                        exclude_label,
                        &crate::ToggleExcluded,
                        &focus,
                    ))
                    .on_click(cx.listener(|bar, _, window, cx| {
                        bar.focus_replace(window, cx);
                        bar.toggle_excluded(window, cx);
                    })),
            )
            .child(
                small_button("skip-current", IconName::ForwardArrow, ui::t("Skip"))
                    .disabled(self.active_match_index.is_none())
                    .on_click(cx.listener(|bar, _, window, cx| {
                        bar.focus_replace(window, cx);
                        bar.advance_after_match(window, cx);
                    })),
            );
        row()
            .child(field_group().child(alignment_element()).child(input))
            .child(actions)
    }

    fn replace_button<A: Action>(
        &self,
        icon: IconName,
        label: &'static str,
        tooltip: &'static str,
        action: &'static A,
        enabled: bool,
        handler: fn(&mut Self, &A, &mut Window, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let focus = self.replacement_editor.focus_handle(cx);
        div()
            .debug_selector(move || format!("ICON-{icon:?}"))
            .child(
                Button::new(action.name(), label)
                    .start_icon(Icon::new(icon).size(IconSize::Small))
                    .style(ButtonStyle::Outlined)
                    .label_size(LabelSize::Small)
                    .disabled(!enabled)
                    .tooltip(Tooltip::for_action_title_in(tooltip, action, &focus))
                    .on_click(cx.listener(move |bar, _, window, cx| {
                        bar.focus_replace(window, cx);
                        handler(bar, action, window, cx);
                    })),
            )
    }

    fn history_menu(&self, replace: bool, cx: &Context<Self>) -> impl IntoElement {
        let search_bar = cx.weak_entity();
        let label = if replace {
            ui::t("Replacement history")
        } else {
            ui::t("Search history")
        };
        let id = if replace {
            "inline-replace-history"
        } else {
            "inline-search-history"
        };
        PopoverMenu::new(id)
            .trigger_with_tooltip(
                small_button((id, 0usize), IconName::Clock, label),
                Tooltip::text(label),
            )
            .anchor(gpui::Anchor::TopLeft)
            .menu(move |window, cx| {
                let bar = search_bar.upgrade()?;
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let state = bar.read(cx);
                    let history = if replace { &state.replacement_history } else { &state.search_history };
                    menu = menu.header(label);
                    if history.len() == 0 {
                        return menu.label(ui::t("No history"));
                    }
                    let mut seen = HashSet::default();
                    for value in history.iter().filter(|entry| seen.insert(*entry)) {
                        let value = value.to_owned();
                        let bar = bar.clone();
                        let preview = util::truncate_and_trailoff(&value, 48).replace('\n', " ↵ ");
                        menu = menu.entry(preview, None, move |window, cx| {
                            bar.update(cx, |bar, cx| {
                                bar.apply_history(&value, replace, window, cx);
                                if replace {
                                    bar.focus_replace(window, cx);
                                } else {
                                    bar.focus(&bar.query_editor.focus_handle(cx), window, cx);
                                }
                            });
                        });
                    }
                    menu.separator().entry(ui::t("Clear history"), None, move |_, cx| {
                        bar.update(cx, |bar, cx| {
                            if replace {
                                bar.replacement_history = SearchHistory::new(
                                    Some(MAX_BUFFER_SEARCH_HISTORY_SIZE),
                                    project::search_history::QueryInsertionBehavior::AlwaysInsert,
                                );
                                bar.replacement_history_cursor.reset();
                            } else {
                                bar.search_history = SearchHistory::new(
                                    Some(MAX_BUFFER_SEARCH_HISTORY_SIZE),
                                    project::search_history::QueryInsertionBehavior::ReplacePreviousIfContains,
                                );
                                bar.search_history_cursor.reset();
                            }
                            cx.notify();
                        });
                    })
                }))
            })
    }

    fn clear_button(&self, replace: bool, cx: &Context<Self>) -> IconButton {
        let (id, label) = if replace {
            ("clear-replacement", ui::t("Clear replacement"))
        } else {
            ("clear-query", ui::t("Clear Search"))
        };
        small_button(id, IconName::XCircle, label).on_click(cx.listener(
            move |bar, _, window, cx| {
                if replace {
                    bar.set_replacement(Some(""), cx);
                    bar.focus_replace(window, cx);
                } else {
                    drop(bar.search("", Some(bar.search_options), false, window, cx));
                    bar.focus(&bar.query_editor.focus_handle(cx), window, cx);
                }
            },
        ))
    }

    fn newline_button(&self, replace: bool, cx: &Context<Self>) -> IconButton {
        let editor = if replace {
            &self.replacement_editor
        } else {
            &self.query_editor
        };
        let editor = editor.clone();
        let label = ui::t("Insert newline");
        small_button(
            ("insert-newline", replace as usize),
            IconName::Return,
            label,
        )
        .tooltip(Tooltip::for_action_title_in(
            label,
            &editor::actions::Newline,
            &editor.focus_handle(cx),
        ))
        .on_click(move |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.update(cx, |editor, cx| editor.insert("\n", window, cx));
        })
    }
}

fn small_button(id: impl Into<gpui::ElementId>, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .shape(IconButtonShape::Square)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn separator(cx: &App) -> Div {
    div()
        .h_4()
        .w_px()
        .mx_1()
        .bg(cx.theme().colors().border_variant)
}

fn row() -> Div {
    h_flex().w_full().gap_x_1().gap_y_0p5().flex_wrap()
}

fn field_group() -> Div {
    h_flex()
        .flex_grow(1.)
        .flex_basis(rems(16.))
        .min_w_0()
        .gap_1()
}

fn action_group() -> Div {
    h_flex().w(rems(17.5)).max_w_full().gap_0p5()
}
