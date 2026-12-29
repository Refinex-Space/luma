use super::*;
use file_icons::FileIcons;
use gpui::{FontWeight, HighlightStyle, Role, StyledText, canvas, uniform_list};
use language::ToPointUtf16 as _;
use picker::PreviewLayout;
use std::path::Path;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, Tooltip, WithScrollbar};

fn small(label: impl Into<SharedString>) -> Label {
    Label::new(label).size(LabelSize::Small)
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tab_index(0_isize)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn scope_name(scope: Option<JavaUsageScope>) -> &'static str {
    match scope {
        None => ui::t("Project"),
        Some(JavaUsageScope::Production) => ui::t("Production sources"),
        Some(JavaUsageScope::Test) => ui::t("Test sources"),
        Some(JavaUsageScope::Unknown) => ui::t("Unclassified"),
        Some(JavaUsageScope::Library) => ui::t("Libraries"),
    }
}

fn position(usage: &JavaUsage) -> String {
    format!(
        "{}:{}",
        u64::from(usage.range.start.line) + 1,
        u64::from(usage.range.start.character) + 1
    )
}

fn empty(icon: IconName, label: &'static str, color: Color) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .p_2()
        .gap_1()
        .child(Icon::new(icon).color(color))
        .child(small(label).text_center().color(color))
}

impl JavaUsagesPanel {
    fn origin(&self, tab: &UsageTab, cx: &App) -> Option<String> {
        let query = tab.query.as_ref()?;
        let anchor = query.anchor;
        let text = query.source.read(cx);
        let snapshot = text.as_text_snapshot();
        if !anchor.is_valid(snapshot) {
            return None;
        }
        let project = self.project.read(cx);
        let tree = project.worktree_for_id(query.symbol.worktree_id(), cx)?;
        let label = if query.symbol.uri().scheme() == "jdt" {
            project
                .lsp_store()
                .read(cx)
                .java_class_title(&query.source)?
        } else {
            text.file()?.path().as_unix_str().to_owned()
        };
        let point = anchor.to_point_utf16(snapshot);
        Some(format!(
            "{} / {}:{}:{}",
            tree.read(cx).root_name_str(),
            label,
            u64::from(point.row) + 1,
            u64::from(point.column) + 1
        ))
    }

    fn tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let selected = self.tab.id;
        let mut tabs = self
            .other_tabs
            .iter()
            .chain([&self.tab])
            .collect::<Vec<_>>();
        tabs.sort_by_key(|tab| tab.id);
        let colors = cx.theme().colors();
        h_flex()
            .id("java-usage-tabs")
            .role(Role::TabList)
            .aria_label(ui::t("Java Usages"))
            .w_full()
            .gap_1()
            .pb_1()
            .children(tabs.into_iter().map(|tab| {
                let id = tab.id;
                let kind = match tab.kind {
                    JavaUsageKind::References => ui::t("References"),
                    JavaUsageKind::Implementations => ui::t("Implementations"),
                };
                let title = match &tab.query {
                    Some(query) => format!("#{id}  {} · {kind}", query.symbol.spelling()),
                    None if tab.state == State::Expired => {
                        format!("#{id}  {}", ui::t("Results changed. Run the query again."))
                    }
                    None => format!("#{id}  {kind}"),
                };
                let mut label = title.clone();
                if let Some(origin) = self.origin(tab, cx) {
                    label.push_str(&format!("  {origin}"));
                }
                if tab.pinned {
                    label.push_str(&format!("  · {}", ui::t("Pinned")));
                }
                h_flex()
                    .id(("java-usage-tab", id))
                    .debug_selector(move || format!("java-usage-tab-{id}"))
                    .role(Role::Tab)
                    .tab_index(0_isize)
                    .aria_selected(id == selected)
                    .aria_label(label.clone())
                    .tooltip(Tooltip::text(label))
                    .min_w_0()
                    .max_w(rems(16.))
                    .flex_1()
                    .h_6()
                    .gap_1()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|tab| tab.border_color(colors.border_focused))
                    .cursor_pointer()
                    .when(id == selected, |tab| tab.bg(colors.element_selected))
                    .when(id != selected, |tab| {
                        tab.hover(|tab| tab.bg(colors.element_hover))
                    })
                    .when(tab.pinned, |tab| {
                        tab.child(
                            Icon::new(IconName::Pin)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .child(small(title).truncate())
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        panel.select_tab(id, window, cx);
                        panel.focus.focus(window, cx);
                    }))
            }))
            .child(
                div()
                    .debug_selector(|| "java-usage-close-tab".into())
                    .child(
                        icon_button("java-usage-close-tab", IconName::Close, ui::t("Close Tab"))
                            .on_click(cx.listener(move |panel, _, window, cx| {
                                if panel.tab.id == selected {
                                    panel.close_tab(window, cx);
                                }
                            })),
                    ),
            )
    }

    fn scope_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let owner = cx.weak_entity();
        let revision = self.revision;
        let scope = self.tab.tree.scope;
        let title = scope_name(scope);
        let choices = std::iter::once(None)
            .chain(self.tab.tree.groups.iter().map(|group| Some(group.scope)))
            .map(|item| {
                let name = scope_name(item);
                let label = if self.has_results() {
                    format!("{name}  {}", self.tab.tree.count(item))
                } else {
                    name.to_owned()
                };
                (item, label)
            })
            .collect::<Vec<_>>();
        PopoverMenu::new("java-usage-scope-menu")
            .trigger(
                Button::new("java-usage-filter", title)
                    .aria_label(ui::t("Scope"))
                    .aria_value(title)
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .start_icon(Icon::new(IconName::Filter).size(IconSize::Small).color(
                        if scope.is_some() {
                            Color::Accent
                        } else {
                            Color::Muted
                        },
                    ))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .truncate(true),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (item, label) in &choices {
                        let item = *item;
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            label.clone(),
                            scope == item,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |panel, cx| {
                                        if panel.revision != revision {
                                            return;
                                        }
                                        panel.set_scope(item, window, cx);
                                        panel.focus.focus(window, cx);
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn filters(&self, cx: &Context<Self>) -> Div {
        h_flex()
            .min_w_0()
            .gap_1()
            .children(
                [
                    (
                        JavaUsageKind::References,
                        "java-references",
                        ui::t("References"),
                        "R",
                    ),
                    (
                        JavaUsageKind::Implementations,
                        "java-implementations",
                        ui::t("Implementations"),
                        "I",
                    ),
                ]
                .into_iter()
                .map(|(kind, id, title, key)| {
                    div().debug_selector(move || id.to_owned()).child(
                        Button::new(id, title)
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .toggle_state(self.tab.kind == kind)
                            .tooltip(Tooltip::text(format!("{title}  ({key})")))
                            .disabled(self.tab.query.is_none())
                            .on_click(cx.listener(move |panel, _, window, cx| {
                                panel.set_kind(kind, window, cx);
                                panel.focus.focus(window, cx);
                            })),
                    )
                }),
            )
            .child(
                div()
                    .flex_none()
                    .h_4()
                    .w_px()
                    .bg(cx.theme().colors().border),
            )
            .child(self.scope_menu(cx))
    }

    fn header(&self, cx: &Context<Self>) -> Div {
        let busy = self.tab.state == State::Loading;
        let revision = self.revision;
        let (pin_icon, pin_label) = if self.tab.pinned {
            (IconName::Unpin, ui::t("Unpin Tab"))
        } else {
            (IconName::Pin, ui::t("Pin Tab"))
        };
        let blocked = match self.tab.state {
            State::Blocked(JavaSemanticState::AwaitingBuildSync) => {
                Some(ui::t("Waiting for Java build synchronization…"))
            }
            State::Blocked(JavaSemanticState::Loading) => Some(ui::t("Importing Java project…")),
            State::Blocked(JavaSemanticState::Ambiguous) => {
                Some(ui::t("Multiple Java language servers are active"))
            }
            _ => None,
        };
        let refresh = if busy {
            icon_button("stop-java-usages", IconName::Stop, ui::t("Cancel search"))
                .icon_color(Color::Error)
                .on_click(cx.listener(move |panel, _, window, cx| {
                    if panel.revision == revision && panel.tab.state == State::Loading {
                        panel.suspend(cx);
                        panel.focus.focus(window, cx);
                    }
                }))
        } else {
            icon_button(
                "refresh-java-usages",
                IconName::RotateCw,
                blocked.unwrap_or_else(|| ui::t("Refresh")),
            )
            .disabled(self.tab.query.is_none() || blocked.is_some())
            .on_click(cx.listener(|panel, _, window, cx| {
                panel.rerun(window, cx);
                panel.focus.focus(window, cx);
            }))
        };
        let preview_label = match (self.tab.preview_enabled, self.compact) {
            (true, true) => ui::t("Back to results"),
            (true, false) => ui::t("Hide usage preview"),
            (false, _) if self.tab.tree.current().is_none() => {
                ui::t("Select a usage to preview its source")
            }
            _ => ui::t("Preview Usages"),
        };
        let preview_icon = if self.tab.preview_enabled && self.compact {
            IconName::ArrowLeft
        } else {
            IconName::PanelRightOpen
        };
        v_flex()
            .w_full()
            .flex_none()
            .py_1()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .when(self.tab.pinned || !self.other_tabs.is_empty(), |header| {
                header.child(self.tabs(cx))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        h_flex()
                            .id("java-usage-target")
                            .min_w_0()
                            .flex_1()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                small(ui::t("Find Usages"))
                                    .weight(FontWeight::SEMIBOLD)
                                    .flex_none(),
                            )
                            .when_some(self.tab.query.as_ref(), |title, query| {
                                title.child(
                                    Label::new(query.symbol.spelling().to_owned())
                                        .weight(FontWeight::MEDIUM)
                                        .color(Color::Accent)
                                        .truncate(),
                                )
                            })
                            .when(self.has_results(), |title| {
                                title.child(
                                    small(self.tab.tree.count(self.tab.tree.scope).to_string())
                                        .color(Color::Muted)
                                        .flex_none(),
                                )
                            })
                            .when_some(self.origin(&self.tab, cx), |title, origin| {
                                title.tooltip(Tooltip::text(origin.clone())).when(
                                    !self.compact,
                                    |title| {
                                        title.child(
                                            small(origin).color(Color::Muted).truncate_start(),
                                        )
                                    },
                                )
                            }),
                    )
                    .when(!self.compact, |bar| bar.child(self.filters(cx)))
                    .child(
                        div().debug_selector(|| "java-usage-pin".into()).child(
                            icon_button("java-usage-pin", pin_icon, pin_label)
                                .disabled(!self.tab.pinned && !self.has_results())
                                .toggle_state(self.tab.pinned)
                                .on_click(cx.listener(move |panel, _, window, cx| {
                                    if panel.revision == revision {
                                        panel.toggle_pin(cx);
                                        panel.focus.focus(window, cx);
                                    }
                                })),
                        ),
                    )
                    .child(refresh)
                    .child(
                        icon_button("java-usage-preview", preview_icon, preview_label)
                            .toggle_state(self.tab.preview_enabled)
                            .disabled(
                                !self.tab.preview_enabled && self.tab.tree.current().is_none(),
                            )
                            .on_click(cx.listener(|panel, _, window, cx| {
                                panel.toggle_preview(window, cx);
                                panel.focus.focus(window, cx);
                            })),
                    )
                    .child(
                        icon_button("close-java-usages", IconName::Close, ui::t("Close Panel"))
                            .on_click(cx.listener(|panel, _, window, cx| panel.close(window, cx))),
                    ),
            )
            .when(self.compact, |bar| bar.child(self.filters(cx)))
    }

    fn open_error(&self) -> &'static str {
        if self.tab.tree.scope == Some(JavaUsageScope::Library) {
            ui::t("Could not open this class. Check its source attachment.")
        } else {
            ui::t("Could not open this Java location")
        }
    }

    fn status(&self, cx: &App) -> Div {
        let partial = self.tab.tree.items.is_partial();
        let omitted = self.tab.tree.items.omitted;
        let detail = if self.tab.state == State::OpenFailed {
            Some((self.open_error().to_owned(), Color::Error))
        } else if self.tab.semantics == Some(JavaSemanticState::Untracked) {
            Some((ui::t("Java project not imported").to_owned(), Color::Muted))
        } else if omitted > 0 {
            Some((
                ui::t("{} entries omitted").replace("{}", &omitted.to_string()),
                Color::Muted,
            ))
        } else {
            self.tab.tree.current().map(|usage| {
                (
                    format!("{}  {}", usage.label, position(usage)),
                    Color::Muted,
                )
            })
        };
        h_flex()
            .w_full()
            .h_6()
            .flex_none()
            .gap_2()
            .px_2()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .when(partial, |bar| {
                bar.child(
                    h_flex()
                        .gap_1()
                        .flex_none()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::XSmall)
                                .color(Color::Warning),
                        )
                        .child(small(ui::t("Partial results")).color(Color::Warning)),
                )
            })
            .child(div().id("java-usage-details").flex_1().min_w_0().when_some(
                detail,
                |bar, (text, color)| {
                    bar.tooltip(Tooltip::text(text.clone()))
                        .child(small(text).color(color).truncate_start())
                },
            ))
            .child(small("JDT LS").color(Color::Muted).flex_none())
    }

    fn empty_results(&self) -> Div {
        let (icon, message, color) = match self.tab.state {
            State::Blocked(JavaSemanticState::Loading) => (
                IconName::Clock,
                ui::t("Importing Java project…"),
                Color::Muted,
            ),
            State::Blocked(JavaSemanticState::AwaitingBuildSync) => (
                IconName::Clock,
                ui::t("Waiting for Java build synchronization…"),
                Color::Muted,
            ),
            State::Blocked(JavaSemanticState::Restricted) => (
                IconName::Lock,
                ui::t("Project is in Restricted Mode"),
                Color::Warning,
            ),
            State::Blocked(JavaSemanticState::Ambiguous) => (
                IconName::Warning,
                ui::t("Multiple Java language servers are active"),
                Color::Warning,
            ),
            State::Blocked(JavaSemanticState::Failed) => (
                IconName::Warning,
                ui::t("Java project import failed"),
                Color::Error,
            ),
            State::Blocked(_) | State::Unavailable => (
                IconName::Info,
                ui::t("Select a symbol in a trusted local Java project with JDT LS"),
                Color::Muted,
            ),
            State::Loading => (
                IconName::MagnifyingGlass,
                ui::t("Querying JDT LS…"),
                Color::Muted,
            ),
            State::Expired => (
                IconName::Warning,
                ui::t("Results changed. Run the query again."),
                Color::Warning,
            ),
            State::Failed => (
                IconName::Warning,
                ui::t(
                    "The Java symbol or server changed, or the query failed. Run the search again.",
                ),
                Color::Error,
            ),
            State::Cancelled => (IconName::Stop, ui::t("Search cancelled"), Color::Muted),
            State::OpenFailed => (IconName::Warning, self.open_error(), Color::Error),
            State::Ready if self.tab.tree.items.is_partial() => (
                IconName::Info,
                ui::t("No matches in the available results"),
                Color::Muted,
            ),
            State::Ready => (
                IconName::MagnifyingGlass,
                ui::t("No static matches in this scope. Dynamic uses may be missing."),
                Color::Muted,
            ),
        };
        empty(icon, message, color)
    }

    pub(super) fn snippet_text(&self, row: Row, window: &Window) -> Option<JavaUsageSnippet> {
        let index = row.project_index()?;
        let snippet = self.snippets.get(&index)?.as_ref()?;
        let usage = self.tab.tree.items.project.get(index)?;
        // Estimate the available monospace columns from the list itself, including
        // split previews and scaled fonts. Measurement passes may not have a width yet.
        let width = self
            .tab
            .scroll
            .0
            .try_borrow()
            .ok()?
            .last_item_size?
            .item
            .width
            / window.rem_size();
        let file = (width * 0.25).min(6.);
        let module = if self.show_module(usage) || usage.source_set.is_some() {
            width * 0.2
        } else {
            0.
        };
        let generated = if usage.generated { 5. } else { 0. };
        let columns = ((width - file - module - generated - 7.5) * 2.).max(0.) as usize;
        fit_snippet(snippet, columns)
    }

    fn show_module(&self, usage: &JavaUsage) -> bool {
        usage.module.is_some()
            && (self.tab.tree.scope.is_some()
                || self
                    .tab
                    .tree
                    .group(usage.scope)
                    .is_none_or(|group| group.module.is_none()))
    }

    fn snippet(&self, row: Row, window: &Window, cx: &App) -> Option<StyledText> {
        let (text, range) = self.snippet_text(row, window)?;
        Some(StyledText::new(text).with_highlights([(
            range,
            HighlightStyle {
                background_color: Some(cx.theme().colors().search_match_background),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            },
        )]))
    }

    fn row(&self, index: usize, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let row = *self.tab.tree.rows.get(index)?;
        let revision = self.revision;
        let selected = self.tab.tree.cursor == index;
        let colors = cx.theme().colors();
        let item = h_flex()
            .id(("java-usage", index))
            .debug_selector(move || format!("java-usage-row-{index}"))
            .role(Role::TreeItem)
            .aria_selected(selected)
            .w_full()
            .min_w_0()
            .h(rems_from_px(26_f32))
            .gap_1p5()
            .px_2()
            .cursor_pointer()
            .when(selected, |item| {
                item.aria_active_descendant().bg(colors.element_selected)
            })
            .when(!selected, |item| {
                item.hover(|style| style.bg(colors.element_hover))
            })
            .on_click(
                cx.listener(move |panel, event: &gpui::ClickEvent, window, cx| {
                    let target = if panel.tab.preview_enabled && event.click_count() == 1 {
                        Target::Preview
                    } else {
                        Target::Editor
                    };
                    panel.activate_row(revision, index, row, target, window, cx);
                }),
            );
        if let Row::Group(scope) = row {
            let group = self.tab.tree.group(scope)?;
            let name = scope_name(Some(scope));
            let chevron = if group.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            let icon = match scope {
                JavaUsageScope::Production => IconName::Code,
                JavaUsageScope::Test => IconName::ListTodo,
                JavaUsageScope::Unknown => IconName::CircleHelp,
                JavaUsageScope::Library => IconName::Archive,
            };
            return Some(
                item.aria_expanded(!group.collapsed)
                    .aria_label(format!("{name}  {}", group.count))
                    .child(
                        Icon::new(chevron)
                            .color(Color::Muted)
                            .size(IconSize::XSmall),
                    )
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .child(small(name).weight(FontWeight::SEMIBOLD))
                    .child(small(group.count.to_string()).color(Color::Muted))
                    .when_some(group.module.clone(), |item, module| {
                        item.child(small(module).color(Color::Muted).truncate())
                    })
                    .into_any_element(),
            );
        }
        let usage = self.tab.tree.hit(index)?;
        let position = position(usage);
        let (path, file) = usage
            .label
            .rsplit_once('/')
            .unwrap_or(("", usage.label.as_str()));
        let icon = if usage.scope == JavaUsageScope::Library {
            Icon::new(IconName::FileLock).color(Color::Muted)
        } else {
            FileIcons::get_icon(Path::new(file), cx)
                .map(Icon::from_path)
                .unwrap_or_else(|| Icon::new(IconName::FileCode).color(Color::Muted))
        };
        let module = usage
            .module
            .iter()
            .filter(|_| self.show_module(usage))
            .chain(&usage.source_set)
            .cloned()
            .collect::<Vec<_>>()
            .join(" / ");
        let line = row
            .project_index()
            .and_then(|index| self.snippets.get(&index)?.as_ref())
            .map_or("", |(text, _)| text.as_str());
        let label = [
            usage.label.as_str(),
            position.as_str(),
            usage.module.as_deref().unwrap_or_default(),
            usage.source_set.as_deref().unwrap_or_default(),
            line,
            if usage.generated {
                ui::t("Generated")
            } else {
                ""
            },
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("  ");
        let item = item
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
            .when(self.tab.tree.scope.is_none(), |item| item.pl_7())
            .child(icon.size(IconSize::Small))
            .child(
                div()
                    .w_24()
                    .max_w(relative(0.25))
                    .flex_none()
                    .child(small(file.to_owned()).truncate_middle()),
            )
            .child(
                div()
                    .min_w(rems(2.8))
                    .flex_none()
                    .child(small(position).color(Color::Accent)),
            )
            .when(usage.generated, |item| {
                item.child(small(ui::t("Generated")).color(Color::Muted).flex_none())
            })
            .child(div().flex_1().min_w_0().overflow_hidden().map(|content| {
                if let Some(snippet) = self.snippet(row, window, cx) {
                    content
                        .debug_selector(move || format!("java-usage-code-{index}"))
                        .font_buffer(cx)
                        .text_ui_sm(cx)
                        .whitespace_nowrap()
                        .child(snippet)
                } else {
                    content.child(small(path.to_owned()).color(Color::Muted).truncate_start())
                }
            }))
            .when(!module.is_empty(), |item| {
                item.child(
                    div()
                        .max_w(relative(0.2))
                        .child(small(module).color(Color::Muted).truncate()),
                )
            });
        let owner = cx.weak_entity();
        Some(
            ui::right_click_menu(("java-usage-menu", index))
                .trigger(move |_, _, _| item)
                .menu(move |window, cx| {
                    let owner = owner.clone();
                    ContextMenu::build(window, cx, move |mut menu, _, _| {
                        for (target, title, icon) in [
                            (
                                Target::Editor,
                                ui::t("Jump to Source"),
                                IconName::ArrowUpRight,
                            ),
                            (Target::Split, ui::t("Open in Right Split"), IconName::Split),
                            (
                                Target::Preview,
                                ui::t("Preview Usages"),
                                IconName::PanelRightOpen,
                            ),
                        ] {
                            let owner = owner.clone();
                            menu = menu.item(ContextMenuEntry::new(title).icon(icon).handler(
                                move |window, cx| {
                                    owner
                                        .update(cx, |panel, cx| {
                                            panel.activate_row(
                                                revision, index, row, target, window, cx,
                                            );
                                        })
                                        .log_err();
                                },
                            ));
                        }
                        menu
                    })
                })
                .into_any_element(),
        )
    }

    fn results(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("java-usages-tree")
            .role(Role::Tree)
            .aria_label(ui::t("Java Usages"))
            .debug_selector(|| "java-usages-tree".into())
            .flex_1()
            .min_w_0()
            .size_full()
            .overflow_hidden()
            .child(
                uniform_list(
                    "java-usages",
                    self.tab.tree.rows.len(),
                    cx.processor(|panel, range: Range<usize>, window, cx| {
                        panel.queue_snippets(range.clone(), window, cx);
                        range
                            .filter_map(|index| panel.row(index, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.tab.scroll)
                .size_full(),
            )
            .vertical_scrollbar_for(&self.tab.scroll, window, cx)
    }

    fn preview(&self, cx: &mut Context<Self>) -> Div {
        let content = match &self.preview {
            Preview::Empty if self.tab.tree.current().is_none() => empty(
                IconName::FileCode,
                ui::t("Select a usage to preview its source"),
                Color::Muted,
            )
            .into_any_element(),
            Preview::Empty => {
                empty(IconName::Clock, ui::t("Loading…"), Color::Muted).into_any_element()
            }
            Preview::Failed => {
                empty(IconName::Warning, self.open_error(), Color::Error).into_any_element()
            }
            Preview::Ready(preview) => preview.render(PreviewLayout::Right, cx),
        };
        v_flex()
            .debug_selector(|| "java-usages-preview".into())
            .h_full()
            .min_w_0()
            .overflow_hidden()
            .when(self.compact, |pane| pane.w_full())
            .when(!self.compact, |pane| {
                pane.w(relative(0.53))
                    .border_l_1()
                    .border_color(cx.theme().colors().border)
            })
            .when_some(self.tab.tree.current(), |pane, usage| {
                pane.child(
                    h_flex()
                        .h_6()
                        .w_full()
                        .gap_1()
                        .px_2()
                        .flex_none()
                        .child(small(usage.label.clone()).truncate_start())
                        .child(small(position(usage)).color(Color::Muted).flex_none())
                        .child(div().flex_1())
                        .child(
                            icon_button(
                                "open-java-usage",
                                IconName::ArrowUpRight,
                                ui::t("Jump to Source"),
                            )
                            .on_click(cx.listener(
                                |panel, _, window, cx| panel.open(Target::Editor, window, cx),
                            )),
                        ),
                )
            })
            .child(div().flex_1().min_h_0().w_full().child(content))
    }
}

impl Render for JavaUsagesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.expire_tabs(cx);
        let compact = self.compact;
        let owner = cx.entity();
        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_group()
            .key_context("JavaUsagesPanel")
            .on_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(49.).to_pixels(window.rem_size());
                        if compact != narrow {
                            owner.update(cx, |panel, cx| {
                                panel.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            )
            .child(self.header(cx))
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_hidden()
                    .map(|body| {
                        if self.tab.tree.rows.is_empty() {
                            return body.child(self.empty_results());
                        }
                        body.when(!self.compact || !self.tab.preview_enabled, |body| {
                            body.child(self.results(window, cx))
                        })
                        .when(self.tab.preview_enabled, |body| {
                            body.child(self.preview(cx))
                        })
                    }),
            )
            .when(self.has_results(), |panel| panel.child(self.status(cx)))
    }
}

pub(super) fn fit_snippet(snippet: &JavaUsageSnippet, columns: usize) -> Option<JavaUsageSnippet> {
    let (line, highlight) = snippet;
    let prefix = line.get(..highlight.start)?;
    let cell_width = |ch: char| match ch {
        '\t' => 4,
        ch if ch.is_ascii() => 1,
        _ => 2,
    };
    let matched = line
        .get(highlight.clone())?
        .chars()
        .map(cell_width)
        .sum::<usize>();
    let before = prefix.chars().map(cell_width).sum::<usize>();
    if before + matched <= columns {
        return Some(snippet.clone());
    }

    // Keep complete identifiers when possible, reserving space for the ellipsis.
    let mut available = columns.saturating_sub(matched + 1);
    let mut start = prefix.len();
    let mut boundary = None;
    for (offset, ch) in prefix.char_indices().rev() {
        let Some(left) = available.checked_sub(cell_width(ch)) else {
            break;
        };
        available = left;
        start = offset;
        if !ch.is_alphanumeric() && !matches!(ch, '_' | '$') {
            boundary = Some(offset + ch.len_utf8());
        }
    }
    if let Some(word) = boundary
        && word < prefix.len()
        && word - start <= 12
    {
        start = word;
    }
    let base = "…".len();
    Some((
        format!("…{}", line.get(start..)?),
        highlight.start - start + base..highlight.end - start + base,
    ))
}
