use std::{ops::Range, path::Path, sync::Arc};

use file_icons::FileIcons;
use gpui::{DismissEvent, Focusable, Role, uniform_list};
use picker::PreviewLayout;
use ui::{Checkbox, ContextMenu, HighlightedLabel, KeyBinding, PopoverMenu, Tooltip, prelude::*};
use zed_actions::{ChangeKeybinding, search};

use super::{Hit, SearchEverywhere, Tab, Target};

impl SearchEverywhere {
    fn find_in_files(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.tab == Tab::Text;
        let action = search::OpenFindInFiles {
            query: self.query.clone(),
            replacement: replace.then(String::new),
            case_sensitive: text && self.filters.case_sensitive,
            whole_word: text && self.filters.whole_word,
            regex: text && self.filters.regex,
            include_ignored: self.filters.include_external,
            ..Default::default()
        };
        self.dismiss_and_dispatch(window, cx, move |context, window, cx| {
            context.focus.dispatch_action(&action, window, cx);
        });
    }

    fn tabs(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(Tab::TABS.into_iter().enumerate().map(|(index, tab)| {
                let selected = tab == self.tab;
                h_flex()
                    .id(("search-tab", index))
                    .debug_selector(move || format!("search-everywhere-tab-{index}"))
                    .role(Role::Tab)
                    .aria_selected(selected)
                    .aria_label(tab.label())
                    .cursor_pointer()
                    .h_6()
                    .px(if compact { rems(0.3) } else { rems(0.65) })
                    .rounded_md()
                    .border_1()
                    .when(selected, |this| {
                        this.bg(colors.text_accent.opacity(0.15))
                            .border_color(colors.text_accent.opacity(0.45))
                    })
                    .when(!selected, |this| {
                        this.border_color(gpui::transparent_black())
                            .hover(|style| style.bg(colors.element_hover))
                    })
                    .child(
                        Label::new(tab.label()).when(compact, |label| label.size(LabelSize::Small)),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.switch_to(tab, window, cx)),
                    )
            }))
    }

    fn tools(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scope = match self.tab {
            Tab::Files | Tab::Text => ui::t("Include Ignored Files"),
            _ => ui::t("Include non-project items"),
        };
        h_flex()
            .flex_none()
            .gap_1()
            .when(self.tab.has_symbol_scope(), |this| {
                let label = if !self.scope_current(cx) {
                    ui::t("Unavailable").into()
                } else if let Some(scope) = self.scope() {
                    scope.label.clone()
                } else if self.include_external() {
                    ui::t("All Places").into()
                } else {
                    ui::t("Project").into()
                };
                let picker = cx.weak_entity();
                let button = Button::new("search-symbol-scope-button", label.clone())
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .aria_role(Role::ComboBox)
                    .aria_label(ui::t("Search scope"))
                    .aria_value(label.clone())
                    .aria_expanded(self.scope_menu.is_deployed())
                    .when(label.chars().count() > 12, |button| {
                        button.width(rems(12.)).truncate(true)
                    })
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    );
                this.child(
                    div().debug_selector(|| "search-symbol-scope".into()).child(
                        PopoverMenu::new("search-symbol-scope-menu")
                            .with_handle(self.scope_menu.clone())
                            .trigger_with_tooltip(
                                button,
                                Tooltip::for_action_title(label, &search::ToggleIncludeIgnored),
                            )
                            .anchor(gpui::Anchor::TopRight)
                            .menu(move |window, cx| {
                                Some(Self::scope_options(&picker.upgrade()?, window, cx))
                            }),
                    ),
                )
            })
            .when(
                !self.tab.has_symbol_scope() && self.tab != Tab::Actions,
                |this| {
                    this.child(
                        Checkbox::new("everywhere-scope", self.filters.include_external.into())
                            .label(scope)
                            .tooltip(Tooltip::for_action_title(
                                scope,
                                &search::ToggleIncludeIgnored,
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_scope(window, cx)),
                            ),
                    )
                },
            )
            .when(self.tab != Tab::Actions, |this| {
                this.child(
                    IconButton::new("everywhere-preview", IconName::DiffUnified)
                        .aria_label(ui::t("Preview"))
                        .toggle_state(self.preview.is_some())
                        .tooltip(Tooltip::for_action_title(
                            ui::t("Preview"),
                            &picker::TogglePreview,
                        ))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_preview(window, cx)),
                        ),
                )
            })
            .when(self.tab == Tab::All, |this| {
                this.child(
                    IconButton::new("everywhere-filter", IconName::FilterFunnel)
                        .aria_label(ui::t("Filter"))
                        .aria_expanded(self.show_filters)
                        .toggle_state(self.show_filters || !self.filters.disabled.is_empty())
                        .tooltip(Tooltip::text(ui::t("Filter")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_filters = !this.show_filters;
                            cx.notify();
                        })),
                )
            })
            .when(matches!(self.tab, Tab::All | Tab::Text), |this| {
                this.child(
                    IconButton::new("everywhere-find-in-files", IconName::FolderSearch)
                        .aria_label(ui::t("Find in Files"))
                        .tooltip(Tooltip::for_action_title(
                            ui::t("Find in Files"),
                            &search::FindInFiles,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.find_in_files(false, window, cx);
                        })),
                )
            })
    }

    fn source_filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_none()
            .flex_wrap()
            .gap_3()
            .px_3()
            .py_1()
            .children(Tab::TABS.into_iter().skip(1).map(|tab| {
                Checkbox::new(
                    ("source", tab as usize),
                    (!self.filters.disabled.contains(&tab)).into(),
                )
                .label(tab.label())
                .on_click(cx.listener(
                    move |this, checked: &ui::ToggleState, window, cx| {
                        if checked.selected() {
                            this.filters.disabled.remove(&tab);
                        } else {
                            this.filters.disabled.insert(tab);
                        }
                        this.refresh(window, cx);
                    },
                ))
            }))
    }

    fn history_menu(&self) -> impl IntoElement {
        let input = self.input.downgrade();
        let history = self.history.clone();
        let tab = self.tab;
        PopoverMenu::new("everywhere-history")
            .trigger_with_tooltip(
                IconButton::new("everywhere-history-button", IconName::Clock)
                    .aria_label(ui::t("Search history"))
                    .icon_color(Color::Muted),
                Tooltip::text(ui::t("Search history")),
            )
            .anchor(gpui::Anchor::TopLeft)
            .menu(move |window, cx| {
                let input = input.upgrade()?;
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let mut seen = collections::HashSet::default();
                    for (_, query) in history
                        .read(cx)
                        .queries
                        .iter()
                        .filter(|(source, query)| {
                            (tab == Tab::All || *source == tab) && seen.insert(query.clone())
                        })
                        .take(15)
                    {
                        let input = input.clone();
                        let label = util::truncate_and_trailoff(query, 64);
                        let query = query.clone();
                        menu = menu.entry(label, None, move |window, cx| {
                            input.update(cx, |input, cx| input.set_text(query.clone(), window, cx));
                            window.focus(&input.focus_handle(cx), cx);
                        });
                    }
                    if seen.is_empty() {
                        if !matches!(tab, Tab::Actions | Tab::All)
                            || history.read(cx).actions.is_empty()
                        {
                            return menu.header(ui::t("No recent searches"));
                        }
                    } else {
                        menu = menu.separator();
                    }
                    let history = history.clone();
                    menu.entry(ui::t("Clear history"), None, move |_, cx| {
                        history.update(cx, |history, cx| {
                            history.clear(tab);
                            cx.notify();
                        });
                    })
                }))
            })
    }

    fn search_field(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = match self.tab {
            Tab::All => ui::t("Type / to see commands"),
            Tab::Files => ui::t("File name or path:line:column"),
            Tab::Classes => ui::t("Search classes"),
            Tab::Symbols => ui::t("Search symbols"),
            Tab::Actions => ui::t("Search actions"),
            Tab::Text => ui::t("Search text"),
        };
        h_flex()
            .flex_none()
            .mx_2()
            .my_1p5()
            .h_9()
            .px_2()
            .gap_1p5()
            .rounded_md()
            .border_2()
            .border_color(cx.theme().colors().border_focused)
            .id("everywhere-search-input")
            .role(Role::SearchInput)
            .aria_label(hint)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle(cx), cx);
                }),
            )
            .child(self.history_menu())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.input.clone()),
            )
            .when(self.query.is_empty(), |this| {
                this.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(Label::new(hint).color(Color::Placeholder)),
                )
            })
            .when(!self.query.is_empty(), |this| {
                this.child(
                    IconButton::new("everywhere-clear", IconName::XCircle)
                        .aria_label(ui::t("Clear"))
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text(ui::t("Clear")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.input
                                .update(cx, |input, cx| input.set_text("", window, cx))
                        })),
                )
            })
            .when(self.tab == Tab::Text, |this| {
                this.child(
                    IconButton::new("everywhere-case", IconName::CaseSensitive)
                        .aria_label(ui::t("Case Sensitive"))
                        .toggle_state(self.filters.case_sensitive)
                        .tooltip(Tooltip::text(ui::t("Case Sensitive")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.filters.case_sensitive = !this.filters.case_sensitive;
                            this.refresh(window, cx);
                        })),
                )
                .child(
                    IconButton::new("everywhere-whole", IconName::WholeWord)
                        .aria_label(ui::t("Whole Word"))
                        .toggle_state(self.filters.whole_word)
                        .tooltip(Tooltip::text(ui::t("Whole Word")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.filters.whole_word = !this.filters.whole_word;
                            this.refresh(window, cx);
                        })),
                )
                .child(
                    IconButton::new("everywhere-regex", IconName::Regex)
                        .aria_label(ui::t("Regular Expression"))
                        .toggle_state(self.filters.regex)
                        .tooltip(Tooltip::text(ui::t("Regular Expression")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.filters.regex = !this.filters.regex;
                            this.refresh(window, cx);
                        })),
                )
            })
    }

    fn row(
        &self,
        index: usize,
        compact: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let hit = self.hits.get(index)?;
        let selected = self.selected == index;
        let unavailable = match hit.target {
            // During list prepaint GPUI may already have moved the previous frame's listeners.
            Target::Action(index) => match self.visible_action(index, cx) {
                Some(action) => self.action_context.presentation_reason(action, window, cx),
                None => Some(ui::t("This action is no longer available")),
            },
            _ => None,
        };
        let detail = unavailable
            .map(SharedString::from)
            .unwrap_or_else(|| hit.detail.clone());
        let colors = cx.theme().colors();
        let icon = match hit.tab {
            Tab::Files => FileIcons::get_icon(Path::new(&*hit.title), cx)
                .map(Icon::from_path)
                .unwrap_or_else(|| Icon::new(IconName::File)),
            Tab::Classes => Icon::new(IconName::Box),
            Tab::Symbols => Icon::new(IconName::Code),
            Tab::Actions => Icon::new(IconName::Command),
            Tab::Text | Tab::All => Icon::new(IconName::TextHighlight),
        };
        let key = hit.key();
        let session = self.search.cancelled.clone();
        Some(
            h_flex()
                .id(("search-row", index))
                .debug_selector(move || format!("search-everywhere-row-{index}"))
                .role(Role::ListBoxOption)
                .aria_label(format!(
                    "{} {} {}",
                    hit.tab.label(),
                    hit.title,
                    hit.location
                ))
                .aria_selected(selected)
                .w_full()
                .h(rems(1.6))
                .gap_1p5()
                .rounded_sm()
                .px_2()
                .cursor_pointer()
                .when_some(unavailable, |row, reason| {
                    row.cursor_not_allowed()
                        .aria_description(reason)
                        .tooltip(Tooltip::text(reason))
                })
                .when(selected, |this| this.bg(colors.element_selected))
                .when(!selected, |this| {
                    this.hover(|style| style.bg(colors.element_hover))
                })
                .on_mouse_move(cx.listener(move |this, _, window, cx| {
                    if this.selected != index {
                        this.select(index, window, cx);
                    }
                }))
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if Arc::ptr_eq(&session, &this.search.cancelled)
                            && let Some(index) = this.hits.iter().position(|hit| hit.key() == key)
                        {
                            this.select(index, window, cx);
                            this.confirm(
                                event.modifiers().alt || event.modifiers().secondary(cx),
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .child(icon.size(IconSize::Small).color(if unavailable.is_some() {
                    Color::Disabled
                } else {
                    Color::Accent
                }))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .overflow_hidden()
                        .child(
                            div()
                                .max_w(relative(if detail.is_empty() { 1. } else { 0.64 }))
                                .min_w_0()
                                .truncate()
                                .child(
                                    HighlightedLabel::new(hit.title.clone(), hit.positions.clone())
                                        .when(unavailable.is_some(), |title| {
                                            title.color(Color::Disabled)
                                        })
                                        .truncate_middle(),
                                ),
                        )
                        .when(!detail.is_empty(), |this| {
                            this.child(
                                Label::new(detail)
                                    .when(unavailable.is_some(), |label| {
                                        label.size(LabelSize::Small)
                                    })
                                    .color(if selected {
                                        Color::Default
                                    } else {
                                        Color::Muted
                                    })
                                    .truncate_start(),
                            )
                        }),
                )
                .map(|row| match &hit.target {
                    Target::File(path) => {
                        let root = self
                            .project
                            .read(cx)
                            .worktree_for_id(path.worktree_id, cx)
                            .map(|tree| tree.read(cx).root_name_str().to_owned());
                        row.when(!compact, |row| {
                            row.when_some(root, |row, root| {
                                row.child(
                                    div()
                                        .max_w(relative(0.22))
                                        .truncate()
                                        .child(Label::new(root).color(Color::Muted)),
                                )
                            })
                        })
                        .child(
                            Icon::new(IconName::Folder)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                    }
                    Target::Action(id) => row.when_some(self.commands.get(*id), |row, command| {
                        // An unbound action must not inherit a shortcut from the search field.
                        row.when_some(
                            ChangeKeybinding::effective_binding(
                                &*command.action,
                                &self.action_context.key_contexts,
                                cx,
                            ),
                            |row, binding| {
                                row.child(
                                    KeyBinding::from_keystrokes(
                                        binding.keystrokes().into(),
                                        KeyBinding::is_vim_mode(cx),
                                    )
                                    .disabled(unavailable.is_some()),
                                )
                            },
                        )
                    }),
                    _ => row.child(
                        Label::new(hit.tab.label())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                })
                .into_any_element(),
        )
    }

    fn empty_message(&self) -> SharedString {
        if let Some(message) = &self.error {
            return message.clone();
        }
        if self.search.pending() {
            return ui::t("Searching…").into();
        }
        if self.tab == Tab::All && self.filters.disabled.len() == Tab::TABS.len() - 1 {
            return ui::t("Select a search category").into();
        }
        match self.tab {
            Tab::Files | Tab::All if self.query.is_empty() => ui::t("No recent files"),
            Tab::Text if self.query.is_empty() => ui::t("Search text"),
            Tab::Classes | Tab::Symbols => ui::t("No matches"),
            _ => ui::t("No matches"),
        }
        .into()
    }

    fn confirm_button(
        &self,
        hit: &Hit,
        button: Button,
        secondary: bool,
        unavailable: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> Button {
        let action: &dyn gpui::Action = if secondary {
            &menu::SecondaryConfirm
        } else {
            &menu::Confirm
        };
        let focus = self.focus_handle(cx);
        let session = self.search.cancelled.clone();
        let key = hit.key();
        button
            .label_size(LabelSize::Small)
            .key_binding(
                KeyBinding::for_action_in(action, &focus, cx)
                    .size(rems_from_px(12_f32))
                    .disabled(unavailable.is_some()),
            )
            .when_some(unavailable, |button, reason| {
                button
                    .disabled(true)
                    .aria_description(reason)
                    .tooltip(Tooltip::text(reason))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if Arc::ptr_eq(&session, &this.search.cancelled)
                    && this
                        .hits
                        .get(this.selected)
                        .is_some_and(|hit| hit.key() == key)
                {
                    this.confirm(secondary, window, cx);
                }
            }))
    }

    fn footer(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selection = self.hits.get(self.selected);
        let action_index = selection.and_then(|hit| match hit.target {
            Target::Action(index) => Some(index),
            _ => None,
        });
        let unavailable =
            action_index.and_then(|index| self.action_unavailable_reason(index, window, cx));
        let request = action_index.and_then(|index| {
            let action = self.current_action(index, window, cx)?;
            ChangeKeybinding::for_action(
                action,
                &self.action_context.focus,
                &self.action_context.key_contexts,
                window,
                cx,
            )
        });
        let progress = self.symbol_progress(cx);
        let indexing = self.search.index_pending && progress.building;
        let footer = h_flex()
            .flex_none()
            .h_8()
            .px_3()
            .gap_2()
            .when_some(selection, |footer, hit| {
                let message = unavailable.or_else(|| {
                    (request.is_none()
                        && action_index.is_some()
                        && self.search.unassignable_action == action_index)
                        .then(|| ui::t("This action cannot be assigned a shortcut."))
                });
                footer.child(
                    div().min_w_0().flex_1().overflow_hidden().child(
                        Label::new(
                            message
                                .map(SharedString::from)
                                .unwrap_or_else(|| hit.location.clone()),
                        )
                        .truncate_start()
                        .size(LabelSize::Small)
                        .color(
                            if message.is_some() && unavailable.is_none() {
                                Color::Error
                            } else {
                                Color::Muted
                            },
                        ),
                    ),
                )
            })
            .when(indexing, |footer| {
                let text = if progress.total == 0 {
                    ui::t("Indexing symbols…").to_owned()
                } else {
                    ui::t("Indexing symbols {done}/{total}")
                        .replace(
                            "{done}",
                            &(progress.reused + progress.parsed + progress.skipped).to_string(),
                        )
                        .replace("{total}", &progress.total.to_string())
                };
                footer.child(Label::new(text).color(Color::Muted).size(LabelSize::Small))
            })
            .when(
                selection.is_some() && self.search.pending() && !indexing,
                |footer| {
                    footer.child(
                        Label::new(ui::t("Searching…"))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                },
            )
            .when(self.truncated && self.tab == Tab::Text, |footer| {
                footer.child(
                    Label::new(ui::t("More results in Find in Files"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            });
        let Some(hit) = selection else {
            return footer;
        };
        if !matches!(hit.target, Target::Action(_)) {
            return footer.child(
                self.confirm_button(
                    hit,
                    Button::new("everywhere-split", ui::t("Open in Right Split"))
                        .color(Color::Accent)
                        .tooltip(Tooltip::for_action_title_in(
                            ui::t("Open in Right Split"),
                            &menu::SecondaryConfirm,
                            &self.focus_handle(cx),
                        )),
                    true,
                    None,
                    cx,
                ),
            );
        }
        footer
            .when_some(request, |footer, request| {
                let label = if request.binding.is_some() {
                    ui::t("Change Keybinding…")
                } else {
                    ui::t("Add Keybinding…")
                };
                footer.child(
                    self.confirm_button(
                        hit,
                        Button::new("everywhere-keybinding", label)
                            .start_icon(Icon::new(IconName::Keyboard).size(IconSize::Small)),
                        true,
                        None,
                        cx,
                    ),
                )
            })
            .child(
                self.confirm_button(
                    hit,
                    Button::new("everywhere-run", ui::t("Run"))
                        .start_icon(
                            Icon::new(IconName::PlayFilled)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .color(Color::Accent),
                    false,
                    unavailable,
                    cx,
                ),
            )
    }
}

impl Render for SearchEverywhere {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = (viewport.width - px(24.))
            .min(rems(48.).to_pixels(window.rem_size()))
            .max(px(1.));
        let height = (viewport.height - px(148.))
            .min(rems(40.).to_pixels(window.rem_size()))
            .max(px(120.));
        let stacked = width < rems(44.).to_pixels(window.rem_size());
        let compact = width < rems(30.).to_pixels(window.rem_size());
        let count = self.hits.len();
        let show_preview = self.preview.is_some()
            && self
                .hits
                .get(self.selected)
                .is_some_and(|item| !matches!(item.target, Target::Action(_)));
        let border_color = cx.theme().colors().border_variant;
        v_flex()
            .id("search-everywhere")
            .debug_selector(|| "search-everywhere".to_owned())
            .key_context("SearchEverywhere")
            .on_action(cx.listener(|this, _: &search::FindInFiles, window, cx| {
                this.find_in_files(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &search::ReplaceInFiles, window, cx| {
                this.find_in_files(true, window, cx)
            }))
            .role(Role::Dialog)
            .aria_label(ui::t("Search Everywhere"))
            .elevation_3(cx)
            .w(width)
            .h(height)
            .overflow_hidden()
            .on_action(
                cx.listener(|this, _: &menu::SelectNext, window, cx| this.step(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, window, cx| this.step(-1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectFirst, window, cx| this.select(0, window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SelectLast, window, cx| {
                this.select(this.hits.len().saturating_sub(1), window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &menu::SelectChild, window, cx| this.cycle(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::SelectParent, window, cx| this.cycle(-1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.confirm(true, window, cx)
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(
                cx.listener(|this, _: &search::ToggleIncludeIgnored, window, cx| {
                    this.toggle_scope(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &picker::TogglePreview, window, cx| {
                this.toggle_preview(window, cx)
            }))
            .child(
                h_flex()
                    .flex_none()
                    .px_2()
                    .py_1p5()
                    .justify_between()
                    .gap_1()
                    .border_b_1()
                    .border_color(border_color)
                    .when(stacked, |this| this.flex_col().items_start())
                    .child(self.tabs(compact, cx))
                    .child(self.tools(cx)),
            )
            .when(self.show_filters, |this| {
                this.child(self.source_filters(cx))
            })
            .child(self.search_field(cx))
            .child(
                div()
                    .id("everywhere-result-list")
                    .role(Role::ListBox)
                    .aria_label(ui::t("Search results"))
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .px_2()
                    .when(count == 0, |this| {
                        this.child(h_flex().w_full().justify_center().px_2().py_3().child(
                            Label::new(self.empty_message()).color(if self.error.is_some() {
                                Color::Error
                            } else {
                                Color::Muted
                            }),
                        ))
                    })
                    .when(count > 0, |this| {
                        this.child(
                            uniform_list(
                                "everywhere-results",
                                count,
                                cx.processor(move |this, range: Range<usize>, window, cx| {
                                    range
                                        .filter_map(|index| this.row(index, compact, window, cx))
                                        .collect::<Vec<_>>()
                                }),
                            )
                            .track_scroll(&self.scroll)
                            .size_full(),
                        )
                    }),
            )
            .when(show_preview, |this| {
                this.when_some(self.preview.as_ref(), |this, preview| {
                    this.child(
                        div()
                            .h(relative(0.4))
                            .border_t_1()
                            .border_color(border_color)
                            .child(preview.render(PreviewLayout::Below, cx)),
                    )
                })
            })
            .child(self.footer(window, cx))
    }
}
