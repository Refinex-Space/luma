use super::{replace::Operation, *};
use crate::search_bar::render_text_input;
use file_icons::FileIcons;
use gpui::{ClickEvent, HighlightStyle, Role, StyledText, uniform_list};
use picker::PreviewLayout;
use ui::{
    Checkbox, ContextMenu, IconButtonShape, IconPosition, PopoverMenu, TintColor, ToggleState,
    Toggleable, Tooltip,
};

trait ContextLabel {
    fn label(self) -> &'static str;
}

impl ContextLabel for SearchContext {
    fn label(self) -> &'static str {
        match self {
            Self::Anywhere => ui::t("Anywhere"),
            Self::Structural => ui::t("Structural Search"),
            Self::Code => ui::t("Except comments and strings"),
            Self::Comments => ui::t("In comments"),
            Self::Strings => ui::t("In string literals"),
            Self::ExceptComments => ui::t("Except comments"),
            Self::ExceptStrings => ui::t("Except string literals"),
        }
    }
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .shape(IconButtonShape::Square)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn count_label(hits: usize, files: usize) -> String {
    ui::t("{count} matches in {files} files")
        .replace("{count}", &hits.to_string())
        .replace("{files}", &files.to_string())
}

fn input(field: &Entity<Editor>, window: &Window, cx: &App) -> Div {
    let colors = cx.theme().colors();
    h_flex()
        .min_w_0()
        .min_h_7()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .border_1()
        .rounded_md()
        .bg(colors.toolbar_background)
        .border_color(if field.focus_handle(cx).is_focused(window) {
            colors.border_focused
        } else {
            colors.border
        })
}

fn field_body(field: &Entity<Editor>, cx: &App) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .child(render_text_input(field, None, cx))
}

impl FindDialog {
    fn toggle(&mut self, option: SearchOptions, window: &mut Window, cx: &mut Context<Self>) {
        if self.context == SearchContext::Structural {
            return;
        }
        self.options.toggle(option);
        self.schedule(window, cx);
    }

    fn reset_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scope = Scope::Project;
        self.use_mask = false;
        self.context = SearchContext::Anywhere;
        self.options = SearchOptions::none();
        self.focus_query(window, cx);
        self.schedule(window, cx);
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirming || self.applying.is_some() {
            self.cancel_confirmation(cx);
            window.focus(&self.query.focus_handle(cx), cx);
        } else {
            cx.emit(DismissEvent);
        }
    }

    fn render_header(&self, compact: bool, window: &Window, cx: &mut Context<Self>) -> Div {
        let title = self.title();
        let waiting = matches!(self.phase, Phase::Waiting | Phase::Scanning);
        let matches = self.results.hits.len();
        let status = if waiting && matches == 0 {
            ui::t("Searching…").to_owned()
        } else if matches > 0 {
            count_label(matches, self.results.files.len())
        } else {
            String::new()
        };
        h_flex()
            .flex_none()
            .gap_1()
            .min_w_0()
            .justify_between()
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Label::new(title).weight(gpui::FontWeight::SEMIBOLD))
                    .when(!compact || !self.use_mask, |row| {
                        row.child(
                            Label::new(status)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Checkbox::new("find-mask-enabled", self.use_mask.into())
                            .label(ui::t("File mask"))
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, state: &ToggleState, window, cx| {
                                this.use_mask = state.selected();
                                let field = if this.use_mask {
                                    &this.mask
                                } else {
                                    &this.query
                                };
                                window.focus(&field.focus_handle(cx), cx);
                                this.schedule(window, cx);
                            })),
                    )
                    .when(self.use_mask, |row| {
                        row.child(
                            input(&self.mask, window, cx)
                                .w(if compact { rems(8.) } else { rems(14.) })
                                .child(field_body(&self.mask, cx)),
                        )
                    })
                    .child(self.context_menu(cx))
                    .child(
                        icon_button(
                            "find-preview",
                            if self.show_preview {
                                IconName::Eye
                            } else {
                                IconName::EyeOff
                            },
                            ui::t("Toggle Preview"),
                        )
                        .toggle_state(self.show_preview)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_preview = !this.show_preview;
                            this.select(this.results.selected, window, cx);
                            cx.notify();
                        })),
                    )
                    .child(if waiting {
                        icon_button("find-stop", IconName::Stop, ui::t("Stop searching")).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.search.take();
                                this.generation += 1;
                                this.phase = Phase::Cancelled;
                                cx.notify();
                            }),
                        )
                    } else {
                        icon_button("find-refresh", IconName::RotateCw, ui::t("Refresh"))
                            .on_click(cx.listener(|this, _, window, cx| this.schedule(window, cx)))
                    })
                    .child(
                        icon_button("find-close", IconName::Close, ui::t("Close"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
    }

    fn context_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let dialog = cx.weak_entity();
        PopoverMenu::new("find-context-menu")
            .trigger(
                icon_button("find-context", IconName::FilterFunnel, self.context.label())
                    .toggle_state(self.context != SearchContext::Anywhere),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let Some(dialog) = dialog.upgrade() else {
                        return menu;
                    };
                    for context in [
                        SearchContext::Anywhere,
                        SearchContext::Structural,
                        SearchContext::Code,
                        SearchContext::Comments,
                        SearchContext::Strings,
                        SearchContext::ExceptComments,
                        SearchContext::ExceptStrings,
                    ] {
                        let dialog = dialog.clone();
                        menu = menu.toggleable_entry(
                            context.label(),
                            dialog.read(cx).context == context,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                dialog.update(cx, |this, cx| {
                                    this.context = context;
                                    this.query.update(cx, |editor, cx| {
                                        editor.set_placeholder_text(
                                            if context == SearchContext::Structural {
                                                ui::t("Code pattern · call($value$)")
                                            } else {
                                                ui::t("Find")
                                            },
                                            window,
                                            cx,
                                        );
                                    });
                                    this.schedule(window, cx);
                                });
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn history_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let dialog = cx.weak_entity();
        PopoverMenu::new("find-history")
            .trigger(icon_button(
                "find-history-button",
                IconName::Clock,
                ui::t("Search history"),
            ))
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let Some(dialog) = dialog.upgrade() else {
                        return menu;
                    };
                    let mut shown = HashSet::default();
                    for entry in dialog
                        .read(cx)
                        .project
                        .read(cx)
                        .search_history(SearchInputKind::Query)
                        .iter()
                        .filter(|q| shown.insert(*q))
                        .take(15)
                    {
                        let dialog = dialog.clone();
                        let text = entry.to_owned();
                        let title = text
                            .chars()
                            .take(65)
                            .collect::<String>()
                            .replace('\n', " ↵ ");
                        menu = menu.entry(title, None, move |window, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.query.update(cx, |editor, cx| {
                                    editor.set_text(text.clone(), window, cx)
                                });
                                dialog.focus_query(window, cx);
                            });
                        });
                    }
                    if shown.is_empty() {
                        menu.header(ui::t("No recent searches"))
                    } else {
                        menu
                    }
                }))
            })
    }

    fn render_input(&self, replace: bool, window: &Window, cx: &Context<Self>) -> Div {
        let field = if replace {
            &self.replacement
        } else {
            &self.query
        };
        input(field, window, cx)
            .debug_selector(move || {
                if replace {
                    "find-replacement".into()
                } else {
                    "find-query".into()
                }
            })
            .flex_none()
            .min_h_8()
            .when(!replace, |row| {
                row.child(
                    icon_button(
                        "toggle-replacement",
                        if self.replace {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        ui::t("Toggle Replace"),
                    )
                    .toggle_state(self.replace)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_replace(!this.replace, window, cx);
                        let field = if this.replace {
                            &this.replacement
                        } else {
                            &this.query
                        };
                        window.focus(&field.focus_handle(cx), cx);
                    })),
                )
            })
            .when(replace, |row| {
                row.child(
                    div().w_6().flex().justify_center().child(
                        Icon::new(IconName::Replace)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(field_body(field, cx))
            .when(!field.read(cx).is_empty(cx), |row| {
                let field = field.clone();
                row.child(
                    icon_button(
                        if replace {
                            "clear-replacement"
                        } else {
                            "clear-find"
                        },
                        IconName::Close,
                        ui::t("Clear"),
                    )
                    .on_click(move |_, window, cx| {
                        window.focus(&field.focus_handle(cx), cx);
                        field.update(cx, |editor, cx| editor.set_text("", window, cx));
                    }),
                )
            })
            .when(!replace, |row| row.child(self.history_menu(cx)))
            .child(
                icon_button(
                    if replace {
                        "replacement-line"
                    } else {
                        "find-line"
                    },
                    IconName::Return,
                    ui::t("Insert newline"),
                )
                .on_click({
                    let field = field.clone();
                    move |_, window, cx| {
                        window.focus(&field.focus_handle(cx), cx);
                        window.dispatch_action(Box::new(editor::actions::Newline), cx);
                    }
                }),
            )
            .when(
                !replace && self.context == SearchContext::Structural,
                |row| {
                    let name = self
                        .current
                        .as_ref()
                        .and_then(|buffer| buffer.read(cx).language())
                        .map(|language| language.name().to_string())
                        .unwrap_or_else(|| ui::t("No language").to_owned());
                    row.child(
                        h_flex()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Code)
                                    .size(IconSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(Label::new(name).size(LabelSize::Small).color(Color::Accent)),
                    )
                },
            )
            .when(
                !replace && self.context != SearchContext::Structural,
                |row| {
                    row.children(
                        [
                            SearchOption::CaseSensitive,
                            SearchOption::WholeWord,
                            SearchOption::Regex,
                        ]
                        .map(|option| {
                            let flag = option.as_options();
                            icon_button(option.label(), option.icon(), option.label())
                                .toggle_state(self.options.contains(flag))
                                .tooltip(move |_, cx| {
                                    Tooltip::for_action(
                                        option.label(),
                                        option.to_toggle_action(),
                                        cx,
                                    )
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.toggle(flag, window, cx)
                                }))
                        }),
                    )
                },
            )
            .when(
                replace && self.context != SearchContext::Structural,
                |row| {
                    row.child(
                        Checkbox::new("preserve-case", self.preserve_case.into())
                            .label(ui::t("Preserve case"))
                            .label_size(LabelSize::Small)
                            .disabled(self.options.contains(SearchOptions::REGEX))
                            .on_click(cx.listener(|this, checked: &ToggleState, _, cx| {
                                this.preserve_case = checked.selected();
                                this.cancel_confirmation(cx);
                                this.update_replacement_preview(cx);
                            })),
                    )
                },
            )
    }

    fn render_scopes(&self, compact: bool, cx: &Context<Self>) -> Div {
        h_flex()
            .flex_none()
            .justify_between()
            .gap_1()
            .child(
                h_flex().gap_0p5().children(
                    [
                        (Scope::Project, ui::t("Project")),
                        (Scope::Directory, ui::t("Directory")),
                        (Scope::Open, ui::t("Open Files")),
                        (Scope::Current, ui::t("Current File")),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (scope, label))| {
                        Button::new(("find-scope", index), label)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .toggle_state(self.scope == scope)
                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                            .disabled(scope == Scope::Current && self.current.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.scope = scope;
                                let field = if scope == Scope::Directory {
                                    &this.directory
                                } else {
                                    &this.query
                                };
                                window.focus(&field.focus_handle(cx), cx);
                                this.schedule(window, cx);
                            }))
                    }),
                ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .when(!compact && self.context != SearchContext::Anywhere, |row| {
                        row.child(
                            Label::new(self.context.label())
                                .size(LabelSize::Small)
                                .color(Color::Accent)
                                .truncate(),
                        )
                    })
                    .child(
                        icon_button(
                            "find-ignored",
                            IconName::FileIgnored,
                            ui::t("Include Ignored"),
                        )
                        .disabled(self.context == SearchContext::Structural)
                        .toggle_state(
                            self.context != SearchContext::Structural
                                && self.options.contains(SearchOptions::INCLUDE_IGNORED),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle(SearchOptions::INCLUDE_IGNORED, window, cx)
                        })),
                    )
                    .child(
                        icon_button("find-reset", IconName::RotateCcw, ui::t("Reset Filters"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.reset_filters(window, cx)),
                            ),
                    ),
            )
    }

    fn render_directory(&self, window: &Window, cx: &Context<Self>) -> Div {
        let dialog = cx.weak_entity();
        let roots = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| {
                (
                    tree.read(cx).id().to_proto(),
                    tree.read(cx).root_name_str().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        let label = roots
            .iter()
            .find(|(id, _)| Some(*id) == self.root)
            .map(|(_, name)| name.as_str())
            .unwrap_or(ui::t("Choose a project root"));
        let root = self.root;
        h_flex()
            .min_w_0()
            .gap_1()
            .flex_none()
            .child(
                PopoverMenu::new("find-worktree")
                    .trigger(
                        Button::new("find-root", label.to_owned())
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::Folder).size(IconSize::Small))
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    )
                    .menu(move |window, cx| {
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            let Some(dialog) = dialog.upgrade() else {
                                return menu;
                            };
                            for (id, label) in &roots {
                                let dialog = dialog.clone();
                                let id = *id;
                                menu = menu.toggleable_entry(
                                    label.clone(),
                                    Some(id) == root,
                                    IconPosition::End,
                                    None,
                                    move |window, cx| {
                                        dialog.update(cx, |this, cx| {
                                            this.root = Some(id);
                                            this.directory.update(cx, |editor, cx| {
                                                editor.set_text("", window, cx)
                                            });
                                            this.schedule(window, cx);
                                        });
                                    },
                                );
                            }
                            menu
                        }))
                    }),
            )
            .child(
                input(&self.directory, window, cx)
                    .flex_1()
                    .child(field_body(&self.directory, cx)),
            )
    }

    fn message(&self, cx: &App) -> Option<SharedString> {
        if let Some(error) = self.error.as_ref() {
            return Some(error.clone());
        }
        if self.applying.is_some() {
            return Some(ui::t("Preparing matches…").into());
        }
        if self.replace && self.project.read(cx).is_read_only(cx) {
            return Some(ui::t("Read-only project").into());
        }
        match self.phase {
            Phase::Limited => {
                Some(ui::t("Result limit reached. Narrow the search to replace.").into())
            }
            Phase::Incomplete if !self.project.read(cx).is_local() => {
                Some(ui::t("Remote results may be incomplete. Replace in open files.").into())
            }
            Phase::Incomplete => {
                Some(ui::t("Some files could not be searched. Replacement is disabled.").into())
            }
            Phase::Cancelled => Some(ui::t("Search stopped").into()),
            _ => None,
        }
    }

    fn render_match(&self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let row = self.results.rows.get(index)?;
        let hit = self.results.hits.get(row.start)?;
        let file = self.results.files.get(hit.file)?;
        let snapshot = &file.snapshot;
        let selected = row.contains(&self.results.selected);
        let first = row.start;
        let start = snapshot.clip_offset(
            hit.range
                .start
                .saturating_sub((hit.point.column as usize).min(80)),
            text::Bias::Left,
        );
        let line_end =
            hit.range.start - hit.point.column as usize + snapshot.line_len(hit.point.row) as usize;
        let end = snapshot.clip_offset(line_end.min(hit.range.start + 280), text::Bias::Right);
        let line: String = snapshot.text_for_range(start..end).collect();
        let trimmed = line.trim_start();
        let start = (end - trimmed.len()).min(hit.range.start);
        let snippet = line.get(start - (end - line.len())..)?.replace('\t', " ");
        let colors = cx.theme().colors();
        let matches = self
            .results
            .hits
            .get(row.clone())?
            .iter()
            .take_while(|hit| hit.range.start < end)
            .filter_map(|hit| {
                let range = hit.range.start.saturating_sub(start)
                    ..hit.range.end.min(end).saturating_sub(start);
                (!range.is_empty()).then_some((
                    range,
                    HighlightStyle {
                        background_color: Some(colors.search_match_background),
                        font_weight: Some(gpui::FontWeight::BOLD),
                        ..Default::default()
                    },
                ))
            });
        let snippet = StyledText::new(snippet).with_highlights(matches);
        let line = format!(
            "{}:{}",
            hit.point.row + 1,
            snapshot.offset_to_point_utf16(hit.range.start).column + 1
        );
        let icon = FileIcons::get_icon(file.key.path.as_std_path(), cx)
            .map(Icon::from_path)
            .unwrap_or_else(|| Icon::new(IconName::File));
        Some(
            h_flex()
                .id(("find-result", index))
                .role(Role::ListBoxOption)
                .aria_selected(selected)
                .aria_label(format!("{} {}", file.path, line))
                .debug_selector(move || format!("find-result-{index}"))
                .w_full()
                .min_w_0()
                .h_7()
                .gap_2()
                .px_2()
                .rounded_sm()
                .cursor_pointer()
                .when(selected, |el| el.bg(colors.element_selected))
                .when(!selected, |el| el.hover(|el| el.bg(colors.element_hover)))
                .when(self.replace, |el| {
                    el.child(
                        Checkbox::new(("find-include", index), (!hit.excluded).into())
                            .disabled(self.phase == Phase::Invalid)
                            .tooltip(Tooltip::text(ui::t("Include in replacement")))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.toggle_excluded(first, window, cx);
                                this.select(first, window, cx);
                            })),
                    )
                })
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .when(hit.excluded && self.replace, |el| el.opacity(0.45))
                        .font_buffer(cx)
                        .text_ui_sm(cx)
                        .child(snippet),
                )
                .when(row.len() > 1, |el| {
                    el.child(
                        Label::new(format!("×{}", row.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Accent),
                    )
                })
                .child(
                    h_flex()
                        .min_w_0()
                        .max_w(relative(0.43))
                        .gap_1()
                        .child(icon.size(IconSize::Small))
                        .child(
                            Label::new(file.path.clone())
                                .truncate_start()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(line)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .flex_none(),
                        ),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.select(first, window, cx);
                    if event.click_count() > 1 {
                        this.jump(false, window, cx);
                    }
                }))
                .into_any_element(),
        )
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.results.hits.is_empty() {
            if self.problem_in_results()
                && let Some(reason) = self.message(cx)
            {
                return v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .p_3()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::XLarge)
                            .color(Color::Warning),
                    )
                    .child(
                        div()
                            .id("find-empty-problem")
                            .debug_selector(|| "find-empty-problem".into())
                            .role(Role::Alert)
                            .aria_label(reason.clone())
                            .min_h_0()
                            .max_h(rems(7.))
                            .max_w_full()
                            .overflow_y_scroll()
                            .whitespace_normal()
                            .child(Label::new(reason).text_center()),
                    )
                    .into_any_element();
            }
            let (icon, message) = match self.phase {
                Phase::Waiting | Phase::Scanning => {
                    (IconName::MagnifyingGlass, ui::t("Searching…"))
                }
                Phase::Empty => (IconName::FolderSearch, ui::t("Enter text to search")),
                Phase::Invalid => (
                    IconName::Warning,
                    ui::t("Check the search pattern and filters"),
                ),
                _ => (IconName::FolderSearch, ui::t("No matches")),
            };
            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(icon).size(IconSize::XLarge).color(Color::Muted))
                .child(Label::new(message).color(Color::Muted))
                .when(
                    self.phase == Phase::Ready
                        && (self.scope != Scope::Project
                            || self.use_mask
                            || self.context != SearchContext::Anywhere),
                    |el| {
                        el.child(
                            Button::new("find-reset-empty", ui::t("Reset Filters")).on_click(
                                cx.listener(|this, _, window, cx| this.reset_filters(window, cx)),
                            ),
                        )
                    },
                )
                .into_any_element();
        }
        uniform_list(
            "find-file-results",
            self.results.rows.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| this.render_match(index, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    }

    fn problem_in_results(&self) -> bool {
        self.results.hits.is_empty()
            && matches!(
                self.phase,
                Phase::Invalid | Phase::Incomplete | Phase::Cancelled
            )
    }

    fn render_footer(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let colors = cx.theme().colors();
        let selected = self
            .results
            .selected()
            .filter(|_| self.phase != Phase::Invalid);
        let count = self
            .results
            .hits
            .len()
            .saturating_sub(self.results.excluded);
        let warning = if self.problem_in_results() {
            None
        } else {
            self.message(cx)
        };
        let expanded = self.confirming;
        v_flex()
            .flex_none()
            .border_t_1()
            .border_color(colors.border_variant)
            .when_some(warning, |el, text| {
                el.child(
                    h_flex().px_3().py_1().min_w_0().child(
                        Label::new(text)
                            .size(LabelSize::Small)
                            .color(if self.applying.is_some() {
                                Color::Muted
                            } else {
                                Color::Warning
                            })
                            .truncate(),
                    ),
                )
            })
            .when(expanded, |el| {
                let files = self
                    .results
                    .hits
                    .iter()
                    .filter(|hit| !hit.excluded)
                    .map(|hit| hit.file)
                    .collect::<HashSet<_>>()
                    .len();
                let message = ui::t("Replace {count} occurrences in {files} files?")
                    .replace("{count}", &count.to_string())
                    .replace("{files}", &files.to_string());
                el.child(
                    h_flex()
                        .track_focus(&self.confirmation_focus)
                        .key_context("FindConfirmation")
                        .gap_2()
                        .px_3()
                        .h_10()
                        .child(
                            Button::new("find-confirm-all", ui::t("Replace all"))
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .disabled(!self.can_run(Operation::All, cx))
                                .end_icon(Icon::new(IconName::Return).size(IconSize::Small))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.confirm_all(window, cx)),
                                ),
                        )
                        .child(
                            Label::new(message)
                                .weight(gpui::FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("find-cancel-confirm", ui::t("Cancel")).on_click(
                                cx.listener(|this, _, window, cx| this.dismiss(window, cx)),
                            ),
                        ),
                )
            })
            .when(!expanded, |el| {
                el.child(
                    h_flex()
                        .h_10()
                        .px_2()
                        .gap_2()
                        .justify_between()
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_1()
                                .when(self.context != SearchContext::Structural, |row| {
                                    row.child(
                                        icon_button(
                                            "find-pin",
                                            IconName::Pin,
                                            ui::t("Show in Find Window"),
                                        )
                                        .disabled(!self.can_run(Operation::Open, cx))
                                        .tooltip(|_, cx| {
                                            Tooltip::for_action(
                                                ui::t("Show in Find Window"),
                                                &OpenResults,
                                                cx,
                                            )
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.pin_results(window, cx)
                                            }),
                                        ),
                                    )
                                    .when(!compact, |row| {
                                        row.child(
                                            Button::new(
                                                "find-pin-label",
                                                ui::t("Show in Find Window"),
                                            )
                                            .label_size(LabelSize::Small)
                                            .disabled(!self.can_run(Operation::Open, cx))
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.pin_results(window, cx)
                                                }),
                                            ),
                                        )
                                    })
                                })
                                .child(
                                    icon_button(
                                        "find-results-tab",
                                        IconName::ThisWindow,
                                        ui::t("Open Results in Editor"),
                                    )
                                    .disabled(!self.can_run(Operation::Open, cx))
                                    .on_click(cx.listener(
                                        |this, _, window, cx| this.run(Operation::Open, window, cx),
                                    )),
                                )
                                .when(
                                    self.context == SearchContext::Structural && !compact,
                                    |row| {
                                        row.child(
                                            Button::new(
                                                "open-structural-results",
                                                ui::t("Open Results in Editor"),
                                            )
                                            .label_size(LabelSize::Small)
                                            .disabled(!self.can_run(Operation::Open, cx))
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.run(Operation::Open, window, cx)
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .when(self.replace && self.results.excluded > 0, |row| {
                                    row.child(
                                        Button::new(
                                            "find-include-all",
                                            ui::t("{} excluded")
                                                .replace("{}", &self.results.excluded.to_string()),
                                        )
                                        .label_size(LabelSize::Small)
                                        .tooltip(Tooltip::text(ui::t("Include all")))
                                        .disabled(self.phase == Phase::Invalid)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.cancel_confirmation(cx);
                                                for hit in &mut this.results.hits {
                                                    hit.excluded = false;
                                                }
                                                this.results.excluded = 0;
                                            }),
                                        ),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    icon_button(
                                        "find-split",
                                        IconName::Split,
                                        ui::t("Open in Right Split"),
                                    )
                                    .disabled(selected.is_none())
                                    .on_click(cx.listener(
                                        |this, _, window, cx| this.jump(true, window, cx),
                                    )),
                                )
                                .when(!self.replace, |row| {
                                    row.child(
                                        Button::new("find-jump", ui::t("Open"))
                                            .style(ButtonStyle::Tinted(TintColor::Accent))
                                            .end_icon(
                                                Icon::new(IconName::Return).size(IconSize::Small),
                                            )
                                            .disabled(selected.is_none())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.jump(false, window, cx)
                                            })),
                                    )
                                })
                                .when(self.replace, |row| {
                                    row.child(
                                        Button::new("find-replace-one", ui::t("Replace"))
                                            .disabled(!self.can_run(Operation::Selected, cx))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.run(Operation::Selected, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new(
                                            "find-replace-all",
                                            format!("{} ({count})", ui::t("Replace all")),
                                        )
                                        .style(ButtonStyle::Tinted(TintColor::Accent))
                                        .disabled(!self.can_run(Operation::All, cx))
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.run(Operation::All, window, cx)
                                            }),
                                        ),
                                    )
                                }),
                        ),
                )
            })
    }
}

impl Render for FindDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = (viewport.width - px(24.))
            .min(window.rem_size() * 58.)
            .max(px(1.));
        let height = (viewport.height - window.rem_size() * 7.5)
            .min(window.rem_size() * 42.)
            .max(px(1.));
        let compact = width / window.rem_size() < 42.;
        // Leave room for at least three complete result rows when the replacement
        // field and diff are visible. The preview can give up space first.
        let reserved = if self.replace { 22.5 } else { 18.5 }
            + if self.scope == Scope::Directory {
                2.
            } else {
                0.
            }
            + if self.message(cx).is_some() { 1.5 } else { 0. };
        let preview_height = (height * 0.32).min(height - window.rem_size() * reserved);
        let preview = self.show_preview
            && self.phase != Phase::Invalid
            && !self.results.hits.is_empty()
            && preview_height >= window.rem_size() * 4.;
        let layout = (
            height,
            preview,
            self.replace,
            self.scope == Scope::Directory,
        );
        if self.last_layout != Some(layout) {
            self.last_layout = Some(layout);
            self.scroll
                .scroll_to_item(self.results.selected_row(), ScrollStrategy::Nearest);
        }
        let colors = cx.theme().colors();
        let border = colors.border_variant;
        let background = colors.editor_background;
        v_flex()
            .id("find-in-files")
            .role(Role::Dialog)
            .aria_label(self.title())
            .debug_selector(|| "find-in-files".into())
            .elevation_3(cx)
            .w(width)
            .h(height)
            .overflow_hidden()
            .key_context("FindInFiles")
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.confirming {
                    if this.confirmation_focus.is_focused(window) {
                        this.confirm_all(window, cx);
                    } else {
                        this.dismiss(window, cx);
                    }
                } else if this.replace && this.replacement.focus_handle(cx).is_focused(window) {
                    this.run(Operation::Selected, window, cx);
                } else {
                    this.jump(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.jump(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.navigate(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.navigate(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectChild, window, cx| {
                this.focus_next(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectParent, window, cx| {
                this.focus_next(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &OpenResults, window, cx| this.pin_results(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ReplaceNext, window, cx| {
                this.run(Operation::Selected, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ReplaceAll, window, cx| {
                    this.run(Operation::All, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleExcluded, window, cx| {
                this.toggle_excluded(this.results.selected, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ResetFilters, window, cx| this.reset_filters(window, cx)),
            )
            .on_action(cx.listener(|this, _: &PreviousHistoryQuery, window, cx| {
                this.history(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &NextHistoryQuery, window, cx| {
                    this.history(false, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleCaseSensitive, window, cx| {
                this.toggle(SearchOptions::CASE_SENSITIVE, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleRegex, window, cx| {
                this.toggle(SearchOptions::REGEX, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleWholeWord, window, cx| {
                this.toggle(SearchOptions::WHOLE_WORD, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleIncludeIgnored, window, cx| {
                this.toggle(SearchOptions::INCLUDE_IGNORED, window, cx)
            }))
            .child(
                v_flex()
                    .px_3()
                    .pt_2()
                    .pb_1p5()
                    .gap_1p5()
                    .flex_none()
                    .child(self.render_header(compact, window, cx))
                    .child(self.render_input(false, window, cx))
                    .when(self.replace, |el| {
                        el.child(self.render_input(true, window, cx))
                    })
                    .child(self.render_scopes(compact, cx))
                    .when(self.scope == Scope::Directory, |el| {
                        el.child(self.render_directory(window, cx))
                    }),
            )
            .child(
                v_flex()
                    .min_h_0()
                    .flex_1()
                    .bg(background)
                    .border_t_1()
                    .border_color(border)
                    .p_1()
                    .child(self.render_list(cx)),
            )
            .when_some(self.results.selected(), |el, (file, hit)| {
                el.child(
                    h_flex()
                        .flex_none()
                        .h_7()
                        .min_w_0()
                        .px_3()
                        .gap_2()
                        .border_t_1()
                        .border_color(border)
                        .child(
                            Label::new(file.path.clone())
                                .size(LabelSize::Small)
                                .truncate_start()
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(format!(
                                "{}:{}",
                                hit.point.row + 1,
                                file.snapshot.offset_to_point_utf16(hit.range.start).column + 1
                            ))
                            .size(LabelSize::Small),
                        )
                        .child(div().flex_1())
                        .child(
                            Label::new(format!(
                                "{} / {}",
                                self.results.selected + 1,
                                self.results.hits.len()
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        )
                        .child(
                            icon_button(
                                "find-previous",
                                IconName::ArrowUp,
                                ui::t("Previous Match"),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.navigate(true, window, cx)),
                            ),
                        )
                        .child(
                            icon_button("find-next", IconName::ArrowDown, ui::t("Next Match"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.navigate(false, window, cx)
                                })),
                        ),
                )
                .when(self.replace, |el| {
                    el.when(self.replacement_preview.is_none(), |el| {
                        el.child(div().flex_none().h_7().bg(background))
                    })
                    .when_some(
                        self.replacement_preview.clone(),
                        |el, (before, after)| {
                            el.child(
                                h_flex()
                                    .min_w_0()
                                    .h_7()
                                    .px_3()
                                    .gap_2()
                                    .flex_none()
                                    .bg(background)
                                    .child(
                                        Label::new(before)
                                            .buffer_font(cx)
                                            .size(LabelSize::Small)
                                            .color(Color::Deleted)
                                            .truncate(),
                                    )
                                    .child(
                                        Icon::new(IconName::ArrowRight)
                                            .size(IconSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Label::new(after)
                                            .buffer_font(cx)
                                            .size(LabelSize::Small)
                                            .color(Color::Created)
                                            .truncate(),
                                    ),
                            )
                        },
                    )
                })
            })
            .when(preview, |el| {
                el.child(
                    div()
                        .h(preview_height)
                        .border_t_1()
                        .border_color(border)
                        .overflow_hidden()
                        .child(self.preview.render(PreviewLayout::Below, cx)),
                )
            })
            .child(self.render_footer(compact, cx))
    }
}
