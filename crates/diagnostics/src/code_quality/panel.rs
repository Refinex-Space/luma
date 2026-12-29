mod java;
use super::{Issue, QualityService, Recheck, Scope, agent::Intent, scope::Run};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy,
    UniformListScrollHandle, actions, container_query, uniform_list,
};
use settings::{SettingsContent, SettingsFile, SettingsStore};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, prelude::*};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelActivity, PanelCount, PanelEvent, PanelStatus},
};

actions!(
    code_quality,
    [
        /// Toggles the Code Quality panel.
        ToggleFocus,
    ]
);

pub(super) fn register(
    workspace: &mut Workspace,
    service: Entity<QualityService>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<QualityPanel>(window, cx);
    });
    java::register(workspace);
    let panel = cx.new(|cx: &mut Context<QualityPanel>| {
        cx.observe(&service, |this, _, cx| {
            let request = this.service.read(cx).run.as_ref().map(|run| run.id);
            if this.request != request {
                this.request = request;
                this.view = if request.is_some() {
                    ReportView::Latest
                } else {
                    ReportView::All
                };
                this.details = false;
                this.collapsed.clear();
            }
            if this.active && this.java.enabled {
                this.refresh_java_view(cx);
            } else if this.active {
                this.rebuild(cx);
            }
            cx.notify();
        })
        .detach();
        QualityPanel {
            java: java::View::default(),
            service,
            focus: cx.focus_handle(),
            active: false,
            search: None,
            view: ReportView::All,
            request: None,
            filters: Filters::default(),
            collapsed: BTreeSet::new(),
            results: Results::default(),
            selection: None,
            details: false,
            scroll: UniformListScrollHandle::new(),
        }
    });
    workspace.add_panel(panel, window, cx);
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Filter {
    Severity,
    Rule,
    Source,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Self::Severity => ui::t("Severity"),
            Self::Rule => ui::t("Rule"),
            Self::Source => ui::t("Source"),
        }
    }

    fn value(self, issue: &Issue) -> &str {
        match self {
            Self::Severity => &issue.severity,
            Self::Rule => &issue.rule,
            Self::Source => issue
                .rule
                .split_once(':')
                .map_or("Sonar", |(source, _)| source),
        }
    }
}

#[derive(Default)]
struct Filters {
    query: String,
    values: std::collections::BTreeMap<Filter, String>,
}

impl Filters {
    fn active(&self) -> bool {
        !self.query.is_empty() || !self.values.is_empty()
    }

    fn matches(&self, issue: &Issue, path_matches: bool) -> bool {
        self.values
            .iter()
            .all(|(filter, value)| filter.value(issue) == value)
            && (self.query.is_empty()
                || path_matches
                || [&issue.message, &issue.rule, &issue.name, &issue.kind]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&self.query)))
    }
}

#[derive(Default)]
struct Results {
    rows: Vec<Row>,
    files: usize,
    total: usize,
    visible: usize,
}

impl Results {
    fn summary(&self) -> String {
        if ui::is_chinese() {
            format!(
                "{} / {} 个问题 · {} 个文件",
                self.visible, self.total, self.files
            )
        } else {
            format!(
                "{} / {} {} · {} {}",
                self.visible,
                self.total,
                if self.total == 1 { "issue" } else { "issues" },
                self.files,
                if self.files == 1 { "file" } else { "files" },
            )
        }
    }
}

#[derive(Clone, PartialEq)]
struct Row {
    path: Arc<PathBuf>,
    issue: Option<usize>,
    stamp: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportView {
    Latest,
    All,
    Current,
}

impl ReportView {
    fn label(self) -> &'static str {
        match self {
            Self::Latest => ui::t("Latest Inspection"),
            Self::All => ui::t("Analyzed Files"),
            Self::Current => ui::t("Current File"),
        }
    }

    fn run(self, service: &QualityService) -> Option<&Run> {
        service.run.as_ref().filter(|_| self == Self::Latest)
    }

    fn includes(self, service: &QualityService, path: &std::path::Path, stamp: u64) -> bool {
        match self {
            Self::Latest => service
                .run
                .as_ref()
                .is_some_and(|run| run.includes(path, stamp)),
            Self::Current => service.current.as_deref() == Some(path),
            Self::All => true,
        }
    }

    fn shows(self, service: &QualityService, path: &std::path::Path, issue: &Issue) -> bool {
        self.run(service)
            .is_none_or(|run| run.shows(path, issue.range))
    }
}

struct QualityPanel {
    java: java::View,
    service: Entity<QualityService>,
    focus: FocusHandle,
    active: bool,
    search: Option<Entity<Editor>>,
    view: ReportView,
    request: Option<u64>,
    filters: Filters,
    collapsed: BTreeSet<PathBuf>,
    results: Results,
    selection: Option<usize>,
    details: bool,
    scroll: UniformListScrollHandle,
}

impl QualityPanel {
    fn set_rule_enabled(&self, rule: String, enabled: bool, cx: &mut Context<Self>) {
        let fs = self.service.read(cx).project.read(cx).fs().clone();
        let written = settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
            update_rule(settings, rule, enabled);
        });
        cx.spawn(async move |panel, cx| {
            if !matches!(written.await, Ok(Ok(())))
                && let Some(panel) = panel.upgrade()
            {
                let service = panel.read_with(cx, |panel, _| panel.service.clone());
                service.update(cx, |service, cx| {
                    service.status =
                        ui::t("Could not save rule. Check your user settings file.").into();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        if self.java.enabled {
            self.rebuild_java(cx);
            return;
        }
        let service = self.service.read(cx);
        let mut results = Results::default();
        for (path, file) in service.results.iter() {
            if !self.view.includes(service, path, file.stamp) {
                continue;
            }
            results.files += 1;
            let path_matches = !self.filters.query.is_empty()
                && path
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&self.filters.query);
            let path = Arc::new(path.clone());
            let collapsed = self.collapsed.contains(path.as_ref());
            let before = results.visible;
            for (index, issue) in file.issues.iter().enumerate() {
                if !self.view.shows(service, &path, issue) {
                    continue;
                }
                results.total += 1;
                if !self.filters.matches(issue, path_matches) {
                    continue;
                }
                if before == results.visible {
                    results.rows.push(Row {
                        path: path.clone(),
                        stamp: file.stamp,
                        issue: None,
                    });
                }
                results.visible += 1;
                if !collapsed {
                    results.rows.push(Row {
                        path: path.clone(),
                        stamp: file.stamp,
                        issue: Some(index),
                    });
                }
            }
            if before == results.visible && file.degraded.is_some() && !self.filters.active() {
                results.rows.push(Row {
                    path,
                    stamp: file.stamp,
                    issue: None,
                });
            }
        }
        let previous = self
            .selection
            .and_then(|index| self.results.rows.get(index));
        self.selection = previous.and_then(|row| results.rows.iter().position(|new| new == row));
        if self.selection.is_none() {
            self.details = false;
            self.selection = results
                .rows
                .iter()
                .position(|row| row.issue.is_some())
                .or_else(|| (!results.rows.is_empty()).then_some(0));
        }
        self.results = results;
        cx.notify();
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        self.collapsed.clear();
        self.selection = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.rebuild(cx);
    }

    fn select(
        &mut self,
        index: usize,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.results.rows.get(index) else {
            return;
        };
        self.selection = Some(index);
        self.details = row.issue.is_some();
        window.focus(&self.focus, cx);
        if activate {
            let path = row.path.as_ref().clone();
            if let Some(issue) = row.issue {
                self.service.update(cx, |service, cx| {
                    if let Some(issue) = service
                        .results
                        .get(&path)
                        .filter(|file| file.stamp == row.stamp)
                        .and_then(|file| file.issues.get(issue))
                    {
                        service.reveal(path, issue.range, window, cx);
                    }
                });
            } else {
                if !self.collapsed.remove(&path) {
                    self.collapsed.insert(path);
                }
                self.rebuild(cx);
            }
        }
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.java.enabled {
            self.java_key("escape", window, cx);
        } else {
            self.details = false;
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            self.cancel(window, cx);
        } else if self.java.enabled {
            self.java_key(key, window, cx);
            return;
        } else if !self.focus.is_focused(window) {
            return;
        } else if key == "/" {
            if let Some(search) = &self.search {
                window.focus(&search.focus_handle(cx), cx);
            }
        } else if let Some(index) = self.selection {
            let next = match key {
                "up" => index.saturating_sub(1),
                "down" => (index + 1).min(self.results.rows.len().saturating_sub(1)),
                "space" | "enter" => index,
                _ => return,
            };
            self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
            self.select(next, key == "enter", window, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn filter_menu(&self, compact: bool, cx: &Context<Self>) -> impl IntoElement {
        let panel = cx.weak_entity();
        let count = self.filters.values.len();
        let label = if count == 0 {
            ui::t("Filter").to_string()
        } else {
            if ui::is_chinese() {
                format!("筛选（{count}）")
            } else {
                format!("Filter ({count})")
            }
        };
        let color = if count == 0 {
            Color::Muted
        } else {
            Color::Accent
        };
        PopoverMenu::new("quality-filters")
            .map(|menu| {
                if compact {
                    menu.trigger_with_tooltip(
                        IconButton::toolbar("filter", IconName::Filter, label.clone())
                            .icon_color(color),
                        Tooltip::text(label),
                    )
                } else {
                    menu.trigger(
                        Button::new("filter", label)
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::Filter)
                                    .size(IconSize::Small)
                                    .color(color),
                            ),
                    )
                }
            })
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let Some(panel) = panel.upgrade() else {
                        return menu;
                    };
                    for filter in [Filter::Severity, Filter::Rule, Filter::Source] {
                        let current = panel.read(cx).filters.values.get(&filter).cloned();
                        let label = current.as_ref().map_or_else(
                            || filter.label().to_owned(),
                            |value| format!("{} · {value}", filter.label()),
                        );
                        let panel = panel.clone();
                        menu = menu.submenu(label, move |mut menu, _, cx| {
                            let current_panel = panel.read(cx);
                            let service = current_panel.service.read(cx);
                            let view = current_panel.view;
                            let values = service
                                .results
                                .iter()
                                .filter(|(path, file)| view.includes(service, path, file.stamp))
                                .flat_map(|(path, file)| {
                                    file.issues
                                        .iter()
                                        .filter(move |issue| view.shows(service, path, issue))
                                })
                                .map(|issue| filter.value(issue))
                                .collect::<BTreeSet<_>>();
                            for value in std::iter::once(None).chain(values.into_iter().map(Some)) {
                                let panel = panel.clone();
                                let label = value.unwrap_or(ui::t("All")).to_string();
                                let checked = current.as_deref() == value;
                                let value = value.map(str::to_owned);
                                menu = menu.toggleable_entry(
                                    label,
                                    checked,
                                    IconPosition::End,
                                    None,
                                    move |_, cx| {
                                        panel.update(cx, |this, cx| {
                                            if let Some(value) = &value {
                                                this.filters.values.insert(filter, value.clone());
                                            } else {
                                                this.filters.values.remove(&filter);
                                            }
                                            this.refilter(cx);
                                        });
                                    },
                                );
                            }
                            menu
                        });
                    }
                    let disabled = disabled_rules(cx).map(str::to_owned).collect::<Vec<_>>();
                    menu.when(!disabled.is_empty(), |menu| {
                        menu.separator().submenu(
                            ui::t("Enable Rule for User"),
                            move |mut menu, _, _| {
                                for rule in &disabled {
                                    let panel = panel.clone();
                                    let rule = rule.clone();
                                    menu = menu.entry(rule.clone(), None, move |_, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.set_rule_enabled(rule.clone(), true, cx);
                                        });
                                    });
                                }
                                menu
                            },
                        )
                    })
                }))
            })
    }

    fn scan_menu(&self, compact: bool, cx: &Context<Self>) -> impl IntoElement {
        let service = self.service.clone();
        self.analysis_trigger(
            PopoverMenu::new("quality-scan"),
            compact,
            ui::t("Analyze"),
            self.service.read(cx).blocked(cx),
        )
        .menu(move |window, cx| {
            Some(ContextMenu::build(window, cx, |menu, _, cx| {
                let directory = service
                    .read(cx)
                    .current
                    .as_deref()
                    .and_then(|path| path.parent())
                    .map(|path| path.to_path_buf());
                let service = service.clone();
                let picker = service.downgrade();
                let available = service.read(cx);
                let current_ready = available
                    .current
                    .as_ref()
                    .is_some_and(|path| available.config(path, cx).is_some());
                let open_ready = available
                    .tracked
                    .values()
                    .any(|(path, _)| available.config(path, cx).is_some());
                let java_ready = current_ready
                    && available.current.as_deref().and_then(super::language_for) == Some("java");
                menu.item(
                    ui::ContextMenuEntry::for_action(
                        Scope::Visible.label(),
                        Box::new(super::AnalyzeVisibleRange),
                    )
                    .when(!current_ready, |item| {
                        item.disabled_with_reason(ui::t("No visible source range"))
                    }),
                )
                .item(
                    ui::ContextMenuEntry::for_action(
                        ui::t("Current File"),
                        Box::new(super::AnalyzeCurrentFile),
                    )
                    .when(!current_ready, |item| {
                        item.disabled_with_reason(ui::t("No eligible files"))
                    }),
                )
                .item(
                    ui::ContextMenuEntry::for_action(
                        ui::t("Open Files"),
                        Box::new(super::AnalyzeOpenFiles),
                    )
                    .when(!open_ready, |item| {
                        item.disabled_with_reason(ui::t("No eligible files"))
                    }),
                )
                .action(Scope::Changes.label(), Box::new(super::AnalyzeChangedFiles))
                .item(
                    ui::ContextMenuEntry::for_action(
                        Scope::Affected.label(),
                        Box::new(super::AnalyzeAffectedJavaFiles),
                    )
                    .when(!java_ready, |item| {
                        item.disabled_with_reason(ui::t("Open a Java source file"))
                    }),
                )
                .separator()
                .when_some(directory, |menu, directory| {
                    menu.entry(ui::t("Current File’s Directory"), None, move |_, cx| {
                        service.update(cx, |service, cx| {
                            service.scan(Scope::Directory(directory.clone()), cx)
                        });
                    })
                })
                .entry(ui::t("Choose File or Folder…"), None, move |_, cx| {
                    let picker = picker.clone();
                    let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
                        files: true,
                        directories: true,
                        multiple: false,
                        prompt: Some(ui::t("Analyze").into()),
                    });
                    cx.spawn(async move |cx| {
                        let selection = selection.await;
                        if let Some(service) = picker.upgrade() {
                            service.update(cx, |service, cx| match selection {
                                Ok(Ok(Some(paths))) => {
                                    if let Some(path) = paths.into_iter().next() {
                                        if service
                                            .project
                                            .read(cx)
                                            .project_path_for_absolute_path(&path, cx)
                                            .is_some()
                                        {
                                            service.scan(Scope::Directory(path), cx);
                                        } else {
                                            service.status =
                                                ui::t("Choose a file or directory in this project")
                                                    .into();
                                            cx.notify();
                                        }
                                    }
                                }
                                Ok(Ok(None)) => {}
                                _ => {
                                    service.status = ui::t("Could not open the file picker").into();
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .detach();
                })
                .action(ui::t("Workspace"), Box::new(super::AnalyzeWorkspace))
                .separator()
                .action(ui::t("Restart Analyzer"), Box::new(super::RestartEngine))
            }))
        })
    }

    fn scope_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = self.view;
        let title = current.label();
        let latest = self.service.read(cx).run.is_some();
        let panel = cx.weak_entity();
        PopoverMenu::new("quality-scope")
            .trigger(
                Button::new("scope", title)
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let panel = panel.upgrade()?;
                Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                    for view in [ReportView::Latest, ReportView::All, ReportView::Current] {
                        if !latest && view == ReportView::Latest {
                            continue;
                        }
                        let panel = panel.clone();
                        menu = menu.toggleable_entry(
                            view.label(),
                            current == view,
                            IconPosition::Start,
                            None,
                            move |window, cx| {
                                panel.update(cx, |panel, cx| {
                                    if panel.view != view {
                                        panel.view = view;
                                        panel.refilter(cx);
                                    }
                                    window.focus(&panel.focus, cx);
                                });
                            },
                        );
                    }
                    if !panel.read(cx).java.enabled && panel.read(cx).has_java(cx) {
                        menu = menu.separator().entry(
                            ui::t("Java Inspections"),
                            None,
                            move |window, cx| {
                                panel.update(cx, |panel, cx| panel.show_java(true, window, cx));
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn analysis_trigger(
        &self,
        menu: PopoverMenu<ContextMenu>,
        compact: bool,
        title: &'static str,
        reason: Option<&'static str>,
    ) -> PopoverMenu<ContextMenu> {
        if compact {
            let button = IconButton::toolbar("inspect", IconName::PlayFilled, title)
                .icon_color(Color::Accent)
                .when_some(reason, |button, reason| {
                    button.disabled(true).aria_description(reason)
                });
            menu.trigger_with_tooltip(button, move |_, cx| {
                if let Some(reason) = reason {
                    Tooltip::with_meta(title, None, reason, cx)
                } else {
                    Tooltip::simple(title, cx)
                }
            })
        } else {
            menu.trigger(
                Button::new("analyze", title)
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .aria_label(title)
                    .when_some(reason, |button, reason| {
                        button
                            .disabled(true)
                            .aria_description(reason)
                            .tooltip(move |_, cx| Tooltip::with_meta(title, None, reason, cx))
                    })
                    .start_icon(
                        Icon::new(IconName::PlayFilled)
                            .size(IconSize::Medium)
                            .color(Color::Accent),
                    )
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
        }
    }

    fn cancel_analysis(&self, cx: &Context<Self>) -> IconButton {
        IconButton::toolbar("cancel", IconName::Stop, ui::t("Cancel Analysis"))
            .icon_color(Color::Error)
            .on_click(cx.listener(|this, _, _, cx| {
                this.service.update(cx, |service, cx| service.cancel(cx));
            }))
    }

    fn hide_button(&self, cx: &Context<Self>) -> impl IntoElement {
        crate::measure_in_tests(
            "quality-hide",
            IconButton::toolbar("quality-hide", IconName::Dash, ui::t("Hide Tool Window"))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
        )
    }

    fn toolbar(&self, compact: bool, cx: &Context<Self>) -> impl IntoElement {
        let running = self.service.read(cx).activity() == PanelActivity::Running;
        let show_menu = compact || self.service.read(cx).run.is_some();
        ui::tool_window_header(ui::t("Code Quality"), cx)
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .when(compact, |title| title.flex_1())
                    .child(
                        Label::new(ui::t("Code Quality"))
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .truncate(),
                    ),
            )
            .when(show_menu, |bar| bar.child(self.scope_menu(cx)))
            .when(!compact, |bar| {
                bar.when(!show_menu, |bar| {
                    bar.children(
                        [ReportView::All, ReportView::Current]
                            .into_iter()
                            .map(|view| {
                                Button::new(
                                    if view == ReportView::Current {
                                        "quality-current"
                                    } else {
                                        "quality-analyzed"
                                    },
                                    view.label(),
                                )
                                .toggle_state(view == self.view)
                                .tab_index(0_isize)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.view = view;
                                        this.refilter(cx);
                                    },
                                ))
                            }),
                    )
                })
                .child(self.filter_bar(false, cx))
                .when(self.has_java(cx), |bar| {
                    bar.child(
                        Button::new("java-inspections", "Java")
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .aria_label(ui::t("Java Inspections"))
                            .tooltip(Tooltip::text(ui::t("Java Inspections")))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_java(true, window, cx)),
                            ),
                    )
                })
            })
            .when(!running, |bar| bar.child(self.scan_menu(compact, cx)))
            .when(running, |bar| bar.child(self.cancel_analysis(cx)))
            .child(
                IconButton::toolbar(
                    "quality-settings",
                    IconName::Settings,
                    ui::t("Code Quality Settings"),
                )
                .on_click(|_, window, cx| {
                    window.dispatch_action(
                        Box::new(zed_actions::OpenSettingsAt {
                            path: "code_quality.enabled".into(),
                            target: Some(zed_actions::OpenSettingsAtTarget::User),
                        }),
                        cx,
                    )
                }),
            )
            .child(self.hide_button(cx))
    }

    fn filter_bar(&self, compact: bool, cx: &Context<Self>) -> Div {
        h_flex()
            .min_w_0()
            .map(|bar| {
                if compact {
                    bar.w_full().flex_shrink_0().px_2().pb_1()
                } else {
                    bar.flex_1().mx_2()
                }
            })
            .gap_1()
            .child(
                h_flex()
                    .h_6()
                    .flex_1()
                    .min_w_0()
                    .px_1p5()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .children(self.search.clone()),
            )
            .child(self.filter_menu(compact, cx))
            .when(self.filters.active(), |bar| {
                bar.child(
                    IconButton::new("clear-quality-filters", IconName::Close)
                        .tab_index(0_isize)
                        .tooltip(Tooltip::text(ui::t("Clear Search and Filters")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(editor) = &this.search {
                                editor.update(cx, |editor, cx| editor.set_text("", window, cx));
                            }
                            this.filters = Filters::default();
                            this.refilter(cx);
                        })),
                )
            })
    }

    fn draft(&mut self, row: &Row, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = row.issue {
            let Some(position) = self.results.rows.iter().position(|current| current == row) else {
                return;
            };
            self.selection = Some(position);
            self.details = true;
            cx.notify();
            self.service.update(cx, |service, cx| {
                service.draft(
                    row.path.as_ref().clone(),
                    row.stamp,
                    index,
                    intent,
                    window,
                    cx,
                )
            });
        }
    }

    fn render_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.results.rows.get(index)?;
        let file = self.service.read(cx).results.get(row.path.as_ref())?;
        let header = row.issue.is_none();
        let target = row.clone();
        let item = ListItem::new(("quality-row", index))
            .inset(true)
            .aria_role(gpui::Role::Button)
            .toggle_state(self.selection == Some(index))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if this.results.rows.get(index) == Some(&target) {
                        this.select(index, header || event.click_count() >= 2, window, cx);
                    }
                }),
            );
        Some(if let Some(issue) = row.issue {
            let issue = file.issues.get(issue)?;
            let (icon, color) = match issue.severity.as_str() {
                "BLOCKER" | "CRITICAL" => (IconName::XCircle, Color::Error),
                "MAJOR" => (IconName::Warning, Color::Warning),
                _ => (IconName::Info, Color::Muted),
            };
            let message = issue.message.clone();
            let metadata = format!(
                "{} · {} · {}",
                issue.severity,
                issue.rule,
                location(issue.range)
            );
            let can_use_agent = self.service.read(cx).agent_available(&row.path, cx);
            let item = item
                .aria_label(format!("{metadata} · {message}"))
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .when(can_use_agent, |item| {
                    let row = row.clone();
                    item.end_slot_on_hover(
                        IconButton::new(("quality-add-agent", index), IconName::Sparkle)
                            .tooltip(Tooltip::text(ui::t(
                                "Add issue and affected lines to Agent draft",
                            )))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.draft(&row, Intent::Add, window, cx);
                            })),
                    )
                })
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(Label::new(message.clone()).truncate().flex_1())
                        .child(
                            div().min_w_0().max_w_32().child(
                                Label::new(issue.rule.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate_start(),
                            ),
                        )
                        .child(
                            Label::new(location(issue.range))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .flex_none(),
                        ),
                );
            let row = row.clone();
            let panel = cx.weak_entity();
            let has_fix = !issue.fixes.is_empty();
            ui::right_click_menu(("quality-context", index))
                .trigger(move |active, _, _| {
                    if active {
                        item.toggle_state(true)
                    } else {
                        item.tooltip(move |_, cx| {
                            Tooltip::with_meta(message.clone(), None, metadata.clone(), cx)
                        })
                    }
                })
                .maybe_menu(move |window, cx| {
                    let panel = panel.upgrade()?;
                    let row = row.clone();
                    let issue = row.clone();
                    let view = panel.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        let mut menu = menu.entry(
                            if has_fix {
                                ui::t("Review Quick Fix")
                            } else {
                                ui::t("Show Rule Details")
                            },
                            None,
                            move |window, cx| {
                                view.update(cx, |view, cx| {
                                    if let Some(index) =
                                        view.results.rows.iter().position(|item| item == &issue)
                                    {
                                        view.select(index, false, window, cx);
                                    }
                                })
                            },
                        );
                        if can_use_agent {
                            menu = menu.separator();
                            for intent in [Intent::Add, Intent::Explain, Intent::Fix] {
                                let panel = panel.clone();
                                let row = row.clone();
                                menu = menu.entry(intent.label(), None, move |window, cx| {
                                    panel.update(cx, |view, cx| {
                                        view.draft(&row, intent, window, cx)
                                    });
                                });
                            }
                        }
                        menu
                    }))
                })
                .into_any_element()
        } else {
            let path = self.service.read(cx).display_path(&row.path, cx);
            let collapsed = self.collapsed.contains(row.path.as_ref());
            let degraded = file.degraded.clone();
            let (directory, name) = path
                .rsplit_once(std::path::is_separator)
                .unwrap_or(("", &path));
            item.aria_label(
                degraded
                    .as_ref()
                    .map_or_else(|| path.clone(), |reason| format!("{path} · {reason}")),
            )
            .start_slot(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(IconSize::Small)
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        Label::new(name.to_owned())
                            .weight(gpui::FontWeight::MEDIUM)
                            .truncate_middle(),
                    )
                    .child(
                        Label::new(directory.to_owned())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_start()
                            .flex_1(),
                    )
                    .when(degraded.is_some(), |row| {
                        row.child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::Info)
                                        .size(IconSize::Small)
                                        .color(Color::Warning),
                                )
                                .child(
                                    Label::new(ui::t("Limited analysis"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .child(
                        Label::new(
                            file.issues
                                .iter()
                                .filter(|issue| {
                                    self.view.shows(self.service.read(cx), &row.path, issue)
                                })
                                .count()
                                .to_string(),
                        )
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                    ),
            )
            .tooltip(move |_, cx| match &degraded {
                Some(reason) => Tooltip::with_meta(path.clone(), None, reason.clone(), cx),
                None => Tooltip::simple(path.clone(), cx),
            })
            .into_any_element()
        })
    }

    fn issue_details(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.results.rows.get(self.selection?)?;
        let index = row.issue?;
        let path = row.path.as_ref();
        let file = self.service.read(cx).results.get(path)?;
        if row.stamp != file.stamp {
            return None;
        }
        let issue = file.issues.get(index)?;
        let rule = issue.rule.clone();
        let disabled = disabled_rules(cx).any(|key| key == rule);
        let mut details = v_flex()
            .id(("quality-details", self.selection?))
            .flex_1()
            .min_w_0()
            .h_full()
            .p_2()
            .gap_2()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .gap_1()
                    .w_full()
                    .child(
                        IconButton::new("close-details", IconName::ArrowLeft)
                            .tab_index(0_isize)
                            .tooltip(Tooltip::text(ui::t("Back to Issues")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.details = false;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new(issue.rule.clone())
                            .color(Color::Accent)
                            .truncate_start(),
                    )
                    .child(
                        Label::new(format!("{} · {}", issue.severity, issue.kind))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate()
                            .flex_1(),
                    )
                    .child(
                        Button::new(
                            "open-location",
                            if ui::is_chinese() {
                                format!("转到 {}", location(issue.range))
                            } else {
                                format!("Go to {}", location(issue.range))
                            },
                        )
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(index) = this.selection {
                                this.select(index, true, window, cx);
                            }
                        })),
                    ),
            )
            .child({
                let path = self.service.read(cx).display_path(path, cx);
                div()
                    .id("quality-details-path")
                    .min_w_0()
                    .child(
                        Label::new(path.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_middle(),
                    )
                    .tooltip(Tooltip::text(path))
            })
            .child(Label::new(issue.message.clone()))
            .when_some(file.degraded.clone(), |details, reason| {
                details.child(
                    h_flex()
                        .id("quality-analysis-limitation")
                        .gap_1()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Info)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new(format!("{} · {reason}", ui::t("Limited analysis")))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate()
                                .flex_1(),
                        )
                        .tooltip(Tooltip::text(reason)),
                )
            })
            .when(self.service.read(cx).agent_available(path, cx), |details| {
                details.child(
                    h_flex().w_full().flex_wrap().gap_1().children(
                        [Intent::Add, Intent::Explain, Intent::Fix]
                            .into_iter()
                            .map(|intent| {
                                let row = row.clone();
                                Button::new(intent.id(), intent.label())
                                    .tab_index(0_isize)
                                    .style(ButtonStyle::Outlined)
                                    .when(intent == Intent::Add, |button| {
                                        button.start_icon(
                                            Icon::new(IconName::Sparkle)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .tooltip(Tooltip::text(ui::t(
                                        "Append this issue and its code to a draft for review",
                                    )))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.draft(&row, intent, window, cx)
                                    }))
                            }),
                    ),
                )
            })
            .child(
                Button::new(
                    "toggle-rule",
                    if disabled {
                        ui::t("Enable Rule for User")
                    } else {
                        ui::t("Disable Rule for User")
                    },
                )
                .tab_index(0_isize)
                .tooltip(Tooltip::text(ui::t(
                    "Project settings can override user rules",
                )))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_rule_enabled(rule.clone(), disabled, cx);
                })),
            )
            .when(!issue.impacts.is_empty(), |details| {
                details.child(
                    Label::new(issue.impacts.clone())
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            });
        for (related_index, related) in issue.related.iter().enumerate() {
            let path = path.clone();
            let range = related.range;
            details = details.child(
                Button::new(
                    ("related", related_index),
                    format!("{} · {}", location(range), related.message),
                )
                .truncate(true)
                .tab_index(0_isize)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.service.update(cx, |service, cx| {
                        service.reveal(path.clone(), range, window, cx)
                    });
                })),
            );
        }
        for (fix_index, fix) in issue.fixes.iter().enumerate() {
            if fix.edits.is_empty() {
                continue;
            }
            let path = path.clone();
            let stamp = row.stamp;
            details = details.child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(Label::new(fix.message.clone()))
                    .children(fix.edits.iter().map(|edit| {
                        let [_, _, line, column] = edit.range;
                        let replacement = if edit.text.is_empty() {
                            ui::t("Delete")
                        } else {
                            &edit.text
                        };
                        Label::new(format!(
                            "{}–{}:{} → {}",
                            location(edit.range),
                            line.saturating_add(1),
                            column.saturating_add(1),
                            replacement
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                    }))
                    .child(
                        Button::new(("apply-fix", fix_index), ui::t("Review Quick Fix"))
                            .tab_index(0_isize)
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.service.update(cx, |service, cx| {
                                    service.preview_fix(
                                        path.clone(),
                                        stamp,
                                        index,
                                        fix_index,
                                        window,
                                        cx,
                                    );
                                });
                            })),
                    ),
            );
        }
        details = details
            .child(
                Label::new(if issue.name.is_empty() {
                    ui::t("Rule Details").to_owned()
                } else {
                    issue.name.clone()
                })
                .weight(gpui::FontWeight::SEMIBOLD),
            )
            .child(if issue.description.is_empty() {
                Label::new(ui::t("No local description available.")).color(Color::Muted)
            } else {
                Label::new(issue.description.clone()).render_code_spans()
            });
        Some(details.into_any_element())
    }

    fn fix_status(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let service = self.service.read(cx);
        let fix = service.tracked_fix.as_ref()?;
        let (status, color) = match fix.state {
            Recheck::Pending => (ui::t("Awaiting recheck"), Color::Muted),
            Recheck::Analyzing(_) => (ui::t("Analyzing…"), Color::Accent),
            Recheck::Stopped => (ui::t("Stopped"), Color::Muted),
            Recheck::Stale => (ui::t("Recheck out of date"), Color::Muted),
            Recheck::Failed => (ui::t("Analysis failed"), Color::Error),
            Recheck::NoCoverage => (ui::t("Insufficient coverage"), Color::Warning),
            Recheck::Uncertain => (ui::t("Issue match uncertain"), Color::Warning),
            Recheck::Present => (ui::t("Issue still reported"), Color::Warning),
            Recheck::Absent => (ui::t("Issue no longer reported"), Color::Success),
        };
        let source = format!(
            "{} · {} · {}:{}",
            fix.id,
            fix.rule,
            service.display_path(&fix.path, cx),
            location(fix.range),
        );
        Some(
            h_flex()
                .id("quality-fix-status")
                .w_full()
                .flex_shrink_0()
                .px_2()
                .pb_1()
                .gap_2()
                .child(
                    Label::new(status)
                        .size(LabelSize::Small)
                        .color(color)
                        .truncate(),
                )
                .child(
                    Label::new(source.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_1()
                        .truncate(),
                )
                .tooltip(move |_, cx| Tooltip::simple(format!("{status} · {source}"), cx))
                .child(
                    Button::new("quality-recheck", ui::t("Recheck Fix"))
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .disabled(matches!(fix.state, Recheck::Analyzing(_)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.service.update(cx, QualityService::recheck_fix);
                        })),
                )
                .child(
                    IconButton::new("quality-stop-tracking", IconName::Close)
                        .tab_index(0_isize)
                        .tooltip(Tooltip::text(ui::t("Stop Tracking Fix")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.service.update(cx, |service, cx| {
                                service.tracked_fix = None;
                                cx.notify();
                            });
                        })),
                ),
        )
    }

    fn inspection_status(&self, service: &QualityService, status: &str) -> String {
        let Some(run) = self.view.run(service) else {
            return status.to_owned();
        };
        let mut summary = run.description();
        if status != ui::t("Ready")
            && status != ui::t("Stopped")
            && status != ui::t("No eligible files")
            && status != ui::t("Finding files…")
        {
            summary.push_str(" · ");
            summary.push_str(status);
        }
        summary
    }

    fn status_bar(
        &self,
        status: String,
        summary: String,
        activity: PanelActivity,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let service = self.service.read(cx);
        let retry = self.view.run(service).filter(|run| {
            activity == PanelActivity::Failed
                && service.activity() == PanelActivity::Failed
                && service.blocked(cx).is_none()
                && run.failed_paths().next().is_some_and(|first| {
                    !matches!(run.scope, Scope::Visible)
                        || service.current.as_deref() == Some(first)
                })
        });
        h_flex()
            .id("quality-status")
            .w_full()
            .flex_shrink_0()
            .px_2()
            .py_0p5()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .id("inspection-status")
                    .role(gpui::Role::Status)
                    .aria_label(status.clone())
                    .aria_description(summary.clone())
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(status.clone())
                            .size(LabelSize::Small)
                            .color(activity_color(activity))
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(status)),
            )
            .when_some(retry, |bar, run| {
                let request = run.id;
                let files = run
                    .failed_paths()
                    .take(5)
                    .filter(|path| {
                        let Some((location, _, _)) = service.config(path, cx) else {
                            return false;
                        };
                        super::scope::Source::capture(service, path, cx).is_some_and(|source| {
                            run.retry_matches(service, path, &location, &source, cx)
                        })
                    })
                    .map(|path| service.display_path(path, cx))
                    .collect::<Vec<_>>()
                    .join("\n");
                bar.child(crate::measure_in_tests(
                    "retry-failed-inspections",
                    Button::new("retry-failed-inspections", ui::t("Retry failed"))
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::RefreshTitle).size(IconSize::Small))
                        .tab_index(0_isize)
                        .aria_description(files.clone())
                        .tooltip(Tooltip::text(files))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.service
                                .update(cx, |service, cx| service.retry_failed(request, cx));
                        })),
                ))
            })
            .child(
                Label::new(summary)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
    }

    fn content(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        if self.java.enabled {
            return self.java_content(compact, cx);
        }
        let service = self.service.read(cx);
        let run = self.view.run(service);
        let status = self.inspection_status(service, service.status_text(cx));
        let activity = run.map_or_else(|| service.activity(), Run::activity);
        let failed = activity == PanelActivity::Failed;
        let empty = if failed && (self.results.files == 0 || run.is_some()) {
            ui::t("Analysis failed")
        } else if let Some(reason) = service.blocked(cx) {
            reason
        } else if run.is_some() && activity == PanelActivity::Stopped {
            ui::t("Inspection stopped")
        } else if run.is_some() && activity == PanelActivity::Incomplete {
            ui::t("Inspection coverage is incomplete")
        } else if run.is_some() && activity == PanelActivity::Running {
            ui::t("Analyzing…")
        } else if run.is_some() && activity == PanelActivity::Idle {
            ui::t("No eligible files")
        } else if self.view == ReportView::Current && service.current.is_none() {
            ui::t("No active file")
        } else if self.results.files == 0 {
            if activity == PanelActivity::Running {
                ui::t("Analyzing…")
            } else if self.view == ReportView::Current {
                ui::t("Current file has not been analyzed")
            } else {
                ui::t("No files analyzed yet")
            }
        } else if self.filters.active() {
            ui::t("No matching issues")
        } else if run.is_some() {
            ui::t("No issues in this inspection scope")
        } else {
            ui::t("No issues in analyzed files")
        };
        let details = if self.details {
            self.issue_details(cx)
        } else {
            None
        };
        let mut body = h_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant);
        if !compact || details.is_none() {
            body = if self.results.rows.is_empty() {
                body.justify_center()
                    .child(Label::new(empty).color(Color::Muted))
            } else {
                body.child(
                    uniform_list(
                        "quality-results",
                        self.results.rows.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|index| this.render_row(index, cx))
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_w_0()
                    .h_full(),
                )
            };
        }
        v_flex()
            .size_full()
            .bg(Workspace::agent_surface_background(&service.workspace, cx)
                .unwrap_or(cx.theme().colors().panel_background))
            .child(self.toolbar(compact, cx))
            .when(compact, |this| this.child(self.filter_bar(true, cx).mt_1()))
            .children(self.fix_status(cx))
            .child(body.children(details))
            .child(self.status_bar(status, self.results.summary(), activity, cx))
    }
}

pub(super) fn disabled_rules(cx: &App) -> impl Iterator<Item = &str> {
    cx.global::<SettingsStore>()
        .get_content_for_file(SettingsFile::User)
        .and_then(|settings| settings.project.code_quality.as_ref()?.rules.as_ref())
        .into_iter()
        .flatten()
        .filter(|(_, rule)| rule.enabled == Some(false))
        .map(|(key, _)| key.as_str())
}

pub(super) fn update_rule(settings: &mut SettingsContent, rule: String, enabled: bool) {
    settings
        .project
        .code_quality
        .get_or_insert_default()
        .rules
        .get_or_insert_default()
        .entry(rule)
        .or_default()
        .enabled = Some(enabled);
}

fn activity_color(activity: PanelActivity) -> Color {
    match activity {
        PanelActivity::Incomplete | PanelActivity::Unknown => Color::Warning,
        PanelActivity::Failed => Color::Error,
        PanelActivity::Running => Color::Accent,
        _ => Color::Muted,
    }
}

fn location([line, column, _, _]: [u32; 4]) -> String {
    format!("{}:{}", line.saturating_add(1), column.saturating_add(1))
}

impl Render for QualityPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        div()
            .key_context("CodeQualityPanel")
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.cancel(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(
                |this, _: &zed_actions::agent::AddSelectionToThread, window, cx| {
                    if this.java.enabled {
                        cx.propagate();
                        return;
                    }
                    if let Some(row) = this
                        .selection
                        .and_then(|index| this.results.rows.get(index))
                        .filter(|row| row.issue.is_some())
                        .cloned()
                    {
                        this.draft(&row, Intent::Add, window, cx);
                    }
                    cx.stop_propagation();
                },
            ))
            .on_key_down(cx.listener(Self::key_down))
            .child(container_query(move |size, window, cx| {
                let compact = size.width < rems_from_px(760_f32).to_pixels(window.rem_size());
                panel.update(cx, |this, cx| this.content(compact, cx))
            }))
    }
}

impl EventEmitter<PanelEvent> for QualityPanel {}

impl Focusable for QualityPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for QualityPanel {
    fn persistent_name() -> &'static str {
        "CodeQualityPanel"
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
        px(240.)
    }
    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(160.))
    }
    fn activation_priority(&self) -> u32 {
        5
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::CircleAlert)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Code Quality"))
    }
    fn button_status(&self, cx: &App) -> PanelStatus {
        let service = self.service.read(cx);
        if service.blocked(cx).is_some() {
            return PanelStatus::default();
        }
        let count = service.results.issue_count;
        PanelStatus {
            activity: service.activity(),
            count: (count > 0).then_some(PanelCount::Issues(count)),
            ..Default::default()
        }
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if !active {
            self.java.stop();
            return;
        }
        if self.search.is_none() {
            let search = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(ui::t("Search issues, rules or files…"), window, cx);
                editor
            });
            cx.subscribe(&search, |this, editor, event, cx| {
                if let EditorEvent::BufferEdited = event {
                    this.filters.query = editor.read(cx).text(cx).trim().to_lowercase();
                    this.refilter(cx);
                }
            })
            .detach();
            self.search = Some(search);
        }
        self.rebuild(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_quality::{FileResult, Related};
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use workspace::MultiWorkspace;

    #[test]
    fn code_quality_summary_retains_filtered_counts() {
        let mut results = Results {
            files: 1,
            total: 1,
            visible: 0,
            ..Default::default()
        };
        assert_eq!(results.summary(), "0 / 1 issue · 1 file");
        results.files = 2;
        results.total = 5;
        results.visible = 3;
        assert_eq!(results.summary(), "3 / 5 issues · 2 files");
    }

    #[test]
    fn code_quality_rule_switch_preserves_parameters() -> anyhow::Result<()> {
        let mut settings: SettingsContent = serde_json::from_str(
            r#"{"code_quality":{"rules":{"python:S1":{"parameters":{"threshold":"2"}}}}}"#,
        )?;
        for enabled in [false, true] {
            update_rule(&mut settings, "python:S1".into(), enabled);
            let rule = settings
                .project
                .code_quality
                .as_ref()
                .and_then(|quality| quality.rules.as_ref()?.get("python:S1"))
                .expect("configured rule");
            assert_eq!(rule.enabled, Some(enabled));
            assert_eq!(
                rule.parameters
                    .as_ref()
                    .and_then(|parameters| parameters.get("threshold"))
                    .map(String::as_str),
                Some("2")
            );
        }
        Ok(())
    }

    fn issue(rule: &str, severity: &str, message: &str) -> Issue {
        Issue {
            rule: rule.into(),
            name: "Local rule".into(),
            severity: severity.into(),
            kind: "CODE_SMELL".into(),
            message: message.into(),
            description: "Local documentation".into(),
            impacts: String::new(),
            range: [0, 2, 0, 3],
            fixes: Vec::new(),
            related: vec![Related {
                message: "See also".into(),
                range: [1, 0, 1, 1],
            }],
        }
    }

    #[gpui::test]
    async fn code_quality_collapsed_button_tracks_scan_and_cancel(cx: &mut TestAppContext) {
        use futures_lite::{StreamExt as _, future::poll_once};
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.run_until_parked();
        let panel = multi.read_with(&*cx, |multi, cx| {
            multi
                .workspace()
                .read(cx)
                .panel::<QualityPanel>(cx)
                .expect("panel")
        });
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        let status = |cx: &gpui::VisualTestContext| {
            panel.read_with(cx, |panel, cx| {
                assert!(!panel.active);
                panel.button_status(cx)
            })
        };
        assert_eq!(status(cx), PanelStatus::default());

        let mut changes = cx.notifications(&panel);
        service.update(cx, |service, cx| service.scan(Scope::Workspace, cx));
        assert_eq!(status(cx).activity, PanelActivity::Running);
        assert_eq!(poll_once(changes.next()).await, Some(Some(())));
        service.update(cx, |service, cx| service.cancel(cx));
        assert_eq!(poll_once(changes.next()).await, Some(Some(())));
        cx.run_until_parked();
        assert_eq!(status(cx).activity, PanelActivity::Stopped);
        service.update(cx, |service, cx| service.scan(Scope::Workspace, cx));
        cx.run_until_parked();
        assert_eq!(status(cx), PanelStatus::default(), "empty worktree");

        let path = PathBuf::from(util::path!("/root/a.py"));
        service.update(cx, |service, cx| {
            service.results.insert(path.clone(), FileResult::default());
            service.next(cx);
        });
        assert_eq!(status(cx).activity, PanelActivity::Completed);
        assert_eq!(status(cx).count, None);
        service.update(cx, |service, cx| {
            service.results.insert(
                path.clone(),
                FileResult {
                    issues: vec![issue("python:S1", "INFO", "Example")],
                    degraded: Some("example".into()),
                    ..Default::default()
                },
            );
            service.next(cx);
        });
        assert_eq!(status(cx).activity, PanelActivity::Incomplete);
        assert_eq!(status(cx).count, Some(PanelCount::Issues(1)));
        let other = PathBuf::from(util::path!("/root/b.py"));
        service.update(cx, |service, cx| {
            for target in [&path, &other] {
                service.results.insert(
                    target.clone(),
                    FileResult {
                        issues: vec![issue("python:S2", "INFO", "Example")],
                        ..Default::default()
                    },
                );
            }
            service.next(cx);
        });
        assert_eq!(status(cx).activity, PanelActivity::Completed);
        assert_eq!(status(cx).count, Some(PanelCount::Issues(2)));
        service.update(cx, |service, cx| service.invalidate(&other, cx));
        assert_eq!(status(cx).activity, PanelActivity::Incomplete);
        assert_eq!(status(cx).count, Some(PanelCount::Issues(1)));
        service.update(cx, |service, cx| service.scan(Scope::Workspace, cx));
        assert_eq!(status(cx).activity, PanelActivity::Running);
        assert_eq!(status(cx).count, Some(PanelCount::Issues(1)));
        service.update(cx, |service, cx| service.cancel(cx));
        assert_eq!(status(cx).activity, PanelActivity::Stopped);
        assert_eq!(status(cx).count, Some(PanelCount::Issues(1)));
        service.update(cx, |service, cx| service.reconfigure(cx));
        assert_eq!(status(cx), PanelStatus::default());
        service.update(cx, |service, cx| {
            // Hold the worker while a queued file becomes unavailable. An earlier
            // successful result must not make the interrupted batch look complete.
            service.running = true;
            service.enqueue(vec![other.clone()], 1, false, cx);
            service.invalidate(&other, cx);
            service.results.insert(path.clone(), FileResult::default());
            service.running = false;
            service.next(cx);
        });
        assert_eq!(status(cx).activity, PanelActivity::Incomplete);
        service.update(cx, |service, cx| service.enqueue(vec![path], 1, false, cx));
        assert_eq!(status(cx).activity, PanelActivity::Incomplete);
    }

    #[gpui::test(iterations = 5)]
    async fn code_quality_button_tracks_edits_restart_and_late_errors(cx: &mut TestAppContext) {
        use crate::code_quality::inspection_actions::tests::setup;
        use futures_lite::{StreamExt as _, future::poll_once};
        use gpui::UpdateGlobal as _;

        let (mut cx, service) = setup(cx).await;
        let path = cx.buffer_lsp_url.to_file_path().expect("file");
        let panel = cx.update_workspace(|workspace, _, cx| {
            workspace.panel::<QualityPanel>(cx).expect("panel")
        });
        let activity = |cx: &gpui::VisualTestContext| {
            panel.read_with(cx, |panel, cx| panel.button_status(cx).activity)
        };
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .code_quality
                        .get_or_insert_default()
                        .max_file_kb = Some(1);
                });
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| service.update(cx, QualityService::cancel));
        assert_eq!(activity(&cx), PanelActivity::Stopped);

        // A small on-disk file with an oversized unsaved edit fails before launching a process.
        let mut changes = cx.notifications(&panel);
        cx.update_buffer(|buffer, cx| buffer.edit([(0..0, " ".repeat(1025))], None, cx));
        cx.run_until_parked();
        assert_eq!(activity(&cx), PanelActivity::Running);
        assert_eq!(poll_once(changes.next()).await, Some(Some(())));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(400));
        cx.update_buffer(|buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(400));
        cx.run_until_parked();
        assert_eq!(activity(&cx), PanelActivity::Running);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(351));
        cx.run_until_parked();
        assert_eq!(activity(&cx), PanelActivity::Failed);
        cx.update(|_, cx| service.update(cx, QualityService::restart));
        assert_eq!(activity(&cx), PanelActivity::Running);
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                service.scan(Scope::Open, cx);
                assert_eq!(service.pending.front(), Some(&path));
                // Deliver the old task's error even though cancellation normally drops its handle.
                service.task.take().expect("analysis").detach();
                service.cancel(cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(activity(&cx), PanelActivity::Stopped);
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                service.restart(cx);
                service.invalidate(&path, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(activity(&cx), PanelActivity::Incomplete);
    }

    #[gpui::test]
    async fn code_quality_fix_is_atomic_versioned_and_undoable(cx: &mut TestAppContext) {
        use crate::code_quality::{Edit, Fix, fixes::Provider};
        use editor::CodeActionProvider;
        use gpui::UpdateGlobal as _;
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let original = "print('😀') # comment";
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({"check.py":original}),
        )
        .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let path = PathBuf::from(util::path!("/root/check.py"));
        let buffer = project
            .update(cx, |project, cx| {
                let location = project.find_project_path(&path, cx).expect("project file");
                project.open_buffer(location, cx)
            })
            .await
            .expect("file");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let panel = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<QualityPanel>(window, cx)
            })
            .expect("panel");
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        let mut finding = issue("python:S139", "MINOR", "Move comment");
        finding.range = [0, 12, 0, 21];
        finding.related = vec![Related {
            message: "Expression".into(),
            range: [0, 0, 0, 5],
        }];
        finding.fixes.push(Fix {
            message: "Move comment".into(),
            edits: vec![
                Edit {
                    range: [0, 11, 0, 21],
                    text: String::new(),
                },
                Edit {
                    range: [0, 0, 0, 0],
                    text: "# comment\n".into(),
                },
            ],
        });
        service.update(cx, |view, cx| {
            view.publish(&path, std::slice::from_ref(&finding), cx)
                .expect("diagnostic");
            let source = super::super::scope::Source::capture(view, &path, cx);
            view.results.insert(
                path.clone(),
                FileResult {
                    stamp: 42,
                    source,
                    buffer: Some((buffer.entity_id(), buffer.read(cx).version())),
                    issues: vec![finding],
                    ..Default::default()
                },
            );
            let entries = buffer.read(cx).buffer_diagnostics(Some(view.server));
            assert_eq!(entries.len(), 2);
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| entry.diagnostic.is_primary)
                    .count(),
                1
            );
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| !entry.diagnostic.is_primary)
                    .count(),
                1
            );
        });
        let provider = Provider(service.downgrade());
        let mut actions = cx
            .update(|window, cx| {
                let anchor = buffer.read(cx).anchor_before(0usize);
                provider.code_actions(&buffer, anchor..anchor, window, cx)
            })
            .await
            .expect("actions");
        let action = actions.pop().expect("one action");
        let apply = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                provider.apply_code_action(buffer.clone(), action.clone(), true, window, cx)
            })
        };
        let pending = apply(cx);
        cx.run_until_parked();
        assert_eq!(buffer.read_with(&*cx, |buffer, _| buffer.text()), original);
        cx.dispatch_action(menu::Confirm);
        pending.await.expect("valid fix");
        buffer.update(cx, |buffer, cx| {
            assert_eq!(buffer.text(), "# comment\nprint('😀')");
            buffer.undo(cx).expect("one undo");
            assert_eq!(buffer.text(), original);
        });
        assert!(
            apply(cx).await.is_err(),
            "undo cannot restore a stale action"
        );
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .code_quality
                        .get_or_insert_default()
                        .enabled = Some(false)
                });
            })
        });
        cx.run_until_parked();
        service.read_with(&*cx, |view, cx| {
            assert_eq!(view.blocked(cx), Some("Disabled"));
            assert!(view.results.is_empty());
            assert!(
                buffer
                    .read(cx)
                    .buffer_diagnostics(Some(view.server))
                    .is_empty()
            );
        });
    }

    #[derive(Default)]
    struct Drafts(Vec<(String, String)>);
    impl gpui::Global for Drafts {}

    fn init_agent(cx: &mut TestAppContext) {
        use crate::code_quality::set_quality_agent;
        use settings::Settings as _;
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
            if project::DisableAiSettings::try_get(cx).is_none() {
                project::DisableAiSettings::register(cx);
            }
            cx.set_global(Drafts::default());
            set_quality_agent(
                |_, buffer, range, summary, _, cx| {
                    let code = buffer
                        .read(cx)
                        .snapshot()
                        .text_for_range(range)
                        .collect::<String>();
                    cx.global_mut::<Drafts>().0.push((summary, code));
                    Ok(())
                },
                cx,
            );
        });
    }

    #[gpui::test]
    async fn code_quality_failed_scan_offers_a_retry_for_its_sources(cx: &mut TestAppContext) {
        use crate::code_quality::inspection_actions::tests::setup;
        use gpui::UpdateGlobal as _;
        let (mut cx, service) = setup(cx).await;
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let config = settings.project.code_quality.get_or_insert_default();
                    config.automatic = Some(false);
                    config.max_file_kb = Some(1);
                });
            });
        });
        cx.simulate_accessibility_activation();
        cx.update_workspace(|workspace, window, cx| {
            workspace
                .focus_panel::<QualityPanel>(window, cx)
                .expect("panel")
        });
        cx.update_buffer(|buffer, cx| buffer.edit([(0..0, " ".repeat(1025))], None, cx));
        cx.update(|_, cx| service.update(cx, |service, cx| service.scan(Scope::Current, cx)));
        cx.run_until_parked();
        let (id, sequence) = cx.read(|cx| {
            let service = service.read(cx);
            assert_eq!(service.activity(), PanelActivity::Failed);
            (service.request_id, service.sequence)
        });
        let button = crate::test_layout::bounds(&mut cx, "retry-failed-inspections");
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("controls"));
        assert!(tree.contains(ui::t("Retry failed")));
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.read(|cx| {
            let service = service.read(cx);
            assert_eq!(service.sequence, sequence + 1);
            assert_ne!(service.request_id, id);
            assert_eq!(service.activity(), PanelActivity::Failed);
        });
    }

    #[gpui::test]
    async fn code_quality_manual_mode_recognizes_a_supported_document(cx: &mut TestAppContext) {
        use crate::code_quality::inspection_actions::tests::setup;
        use gpui::UpdateGlobal as _;
        let (mut cx, service) = setup(cx).await;
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let quality = settings.project.code_quality.get_or_insert_default();
                    quality.enabled = Some(true);
                    quality.automatic = Some(false);
                });
            });
        });
        cx.simulate_accessibility_activation();
        let panel = cx.update_workspace(|workspace, window, cx| {
            workspace
                .focus_panel::<QualityPanel>(window, cx)
                .expect("quality")
        });
        for java in [false, true] {
            if java {
                cx.dispatch_action(editor::actions::OpenInspections);
            }
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            cx.update(|window, cx| {
                let service = service.read(cx);
                assert_eq!(service.activity(), PanelActivity::Idle);
                assert_eq!(panel.read(cx).java.enabled, java);
                assert_eq!(service.status_text(cx), ui::t("Manual"));
                let current = service.current.as_ref().expect("active editor");
                assert_eq!(
                    service.config(current, cx).expect("supported").2.automatic,
                    Some(false)
                );
                let tree = window.debug_a11y_tree_json().expect("controls");
                let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
                let nodes = tree["nodes"].as_object().expect("nodes");
                assert!(
                    nodes.values().any(|node| node["aria"]["role"] == "Status"
                        && node["aria"]["label"] == ui::t("Manual")),
                    "missing manual status in Java view={java}"
                );
                assert!(
                    !tree
                        .to_string()
                        .contains(ui::t("Waiting for a supported file"))
                );
            });
        }
    }

    #[gpui::test]
    async fn quality_toolbar_disables_analysis_and_hides_without_discarding_filters(
        cx: &mut TestAppContext,
    ) {
        init_agent(cx);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .project
                    .code_quality
                    .get_or_insert_default()
                    .enabled = Some(false);
            });
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window = cx.open_window(gpui::size(px(396.), px(490.)), |window, cx| {
            MultiWorkspace::test_new(project, window, cx)
        });
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("window");
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_accessibility_activation();
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace
                .focus_panel::<QualityPanel>(window, cx)
                .expect("quality")
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel
                .search
                .as_ref()
                .expect("filter")
                .update(cx, |editor, cx| editor.set_text("scope", window, cx));
        });
        cx.run_until_parked();
        let controls = cx.update(|window, _| {
            let tree = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
            tree["nodes"].as_object().expect("nodes").clone()
        });
        let named = |label: &str| {
            controls
                .values()
                .find(|node| node["aria"]["label"] == label)
        };
        assert!(named(ui::t("Code Quality Settings")).is_some());
        assert_eq!(
            named(ui::t("Analyze")).expect("analysis")["aria"]["description"],
            ui::t("Disabled")
        );
        assert!(named(ui::t("Hide Tool Window")).is_some());
        let hide = crate::test_layout::bounds(&mut cx, "quality-hide");
        cx.simulate_click(hide.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        workspace.update_in(&mut cx, |workspace, window, cx| {
            assert!(!workspace.bottom_dock().read(cx).is_open());
            workspace
                .focus_panel::<QualityPanel>(window, cx)
                .expect("reopen");
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                panel.search.as_ref().expect("filter").read(cx).text(cx),
                "scope"
            );
            assert_eq!(panel.button_status(cx), PanelStatus::default());
        });
    }

    #[gpui::test]
    async fn code_quality_agent_uses_the_issue_file_and_refuses_stale_content(
        cx: &mut TestAppContext,
    ) {
        use gpui::UpdateGlobal as _;
        init_agent(cx);
        let fs = FakeFs::new(cx.executor());
        let code = "const value = foo();\nif (value === value) show();\n";
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({"Main.java":"class Main {}","check.js":code}),
        )
        .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        let path = PathBuf::from(util::path!("/root/check.js"));
        let buffer = project
            .update(cx, |project, cx| {
                let location = project.find_project_path(&path, cx).expect("project file");
                project.open_buffer(location, cx)
            })
            .await
            .expect("file");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let panel = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<QualityPanel>(window, cx)
            })
            .expect("panel");
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        let mut finding = issue("javascript:S6679", "MINOR", "Use Number.isNaN");
        finding.range = [1, 4, 1, 19];
        service.update(cx, |view, cx| {
            view.current = Some(util::path!("/root/Main.java").into());
            let source = super::super::scope::Source::capture(view, &path, cx);
            view.results.insert(
                path.clone(),
                FileResult {
                    stamp: 7,
                    source,
                    buffer: Some((buffer.entity_id(), buffer.read(cx).version())),
                    digest: Some(ring::digest::digest(&ring::digest::SHA256, code.as_bytes())),
                    issues: vec![finding],
                    ..Default::default()
                },
            );
        });
        let draft = |cx: &mut gpui::VisualTestContext, stamp| {
            service.update_in(cx, |view, window, cx| {
                view.draft(path.clone(), stamp, 0, Intent::Fix, window, cx)
            });
            cx.run_until_parked();
        };
        draft(cx, 7);
        cx.update(|_, cx| {
            let fix = service.read(cx).tracked_fix.as_ref().expect("tracking");
            assert_eq!(fix.state, Recheck::Pending);
            assert_eq!(fix.path, path);
            let drafts = &cx.global::<Drafts>().0;
            let (summary, snippet) = drafts.first().expect("attached issue");
            assert!(summary.contains("javascript:S6679") && summary.contains("check.js:2:5"));
            assert!(
                summary.contains(&fix.id) && fix.id.starts_with("Q-"),
                "fix draft needs a stable issue identifier"
            );
            assert!(!summary.contains("Main.java"));
            assert_eq!(snippet, "if (value === value) show();");
        });
        // The last unsaved change can disappear while Git is still computing
        // its diff. A later request must keep its own queue for the same path.
        for replaced in [false, true] {
            let check = service.update(cx, |service, cx| {
                let source = super::super::scope::Source::capture(service, &path, cx)
                    .expect("current source");
                let stamp = service.sequence;
                service.active_analysis = Some(path.clone());
                service.tracked_fix.as_mut().expect("tracking").state = Recheck::Analyzing(stamp);
                let mut run = Run::new(service.request_id, Scope::Changes, false);
                run.plan(std::slice::from_ref(&path), &Default::default(), 0);
                if !replaced {
                    run.start(&path, stamp, source.identity());
                }
                service.run = Some(run);
                let snapshot = buffer.read(cx).text_snapshot();
                let path = path.clone();
                let buffer = buffer.clone();
                cx.spawn(async move |this, cx| {
                    QualityService::project_changes(
                        &this, &buffer, &path, stamp, &source, &snapshot, cx,
                    )
                    .await
                })
            });
            assert!(
                check.await.is_err(),
                "no changed lines must stop the old worker"
            );
            service.update(cx, |service, _| {
                let run = service.run.take().expect("scope");
                assert_eq!(run.exclusive(&path), replaced);
                assert!(service.active_analysis.is_none());
                assert_eq!(
                    service.tracked_fix.as_ref().expect("tracking").state,
                    Recheck::NoCoverage
                );
            });
        }
        draft(cx, 6);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// changed\n")], None, cx);
        });
        service.read_with(&*cx, |service, cx| {
            let fix = service.tracked_fix.as_ref().expect("tracking");
            assert_eq!(fix.state, Recheck::Stale);
            let buffer = buffer.read(cx);
            let mut moved = issue("javascript:S6679", "MINOR", "Use Number.isNaN");
            moved.range = [2, 4, 2, 19];
            let mut report = FileResult {
                digest: Some(ring::digest::digest(
                    &ring::digest::SHA256,
                    buffer.text().as_bytes(),
                )),
                issues: vec![moved.clone()],
                ..Default::default()
            };
            let (_, _, mut options) = service.config(&path, cx).expect("options");
            assert_eq!(fix.compare(&report, buffer, &options), Recheck::Present);
            moved.range = [1, 4, 1, 9];
            report.issues = vec![moved];
            assert_eq!(fix.compare(&report, buffer, &options), Recheck::Uncertain);
            report.issues.clear();
            report.degraded = Some("Incomplete type information".into());
            assert_eq!(fix.compare(&report, buffer, &options), Recheck::NoCoverage);
            report.degraded = None;
            options
                .rules
                .get_or_insert_default()
                .entry(fix.rule.clone())
                .or_default()
                .enabled = Some(false);
            assert_eq!(fix.compare(&report, buffer, &options), Recheck::NoCoverage);
        });
        draft(cx, 7);
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(true.into())
                });
            })
        });
        cx.run_until_parked();
        service.read_with(&*cx, |service, cx| {
            assert!(!service.agent_available(&path, cx));
            assert_eq!(cx.global::<Drafts>().0.len(), 1);
        });
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .code_quality
                        .get_or_insert_default()
                        .exclude = Some(vec!["*.js".into()]);
                })
            })
        });
        cx.run_until_parked();
        service.update(cx, |service, cx| {
            assert!(service.config(&path, cx).is_none());
            service.recheck_fix(cx);
            assert_eq!(
                service.tracked_fix.as_ref().expect("fix").state,
                Recheck::NoCoverage
            );
        });
    }

    #[gpui::test]
    #[ignore = "requires an offline LUMA_TEST_QUALITY_BUNDLE and the Spring Guides fixture"]
    async fn java_inspections_real_debounce_and_sonar_fix(cx: &mut TestAppContext) {
        use std::path::PathBuf;
        cx.executor().allow_parking();
        init_agent(cx);
        let root =
            PathBuf::from(std::env::var_os("LUMA_TEST_SPRING_ROOT").expect("Spring fixture"));
        let relative =
            "application/src/main/java/com/example/multimodule/application/DemoApplication.java";
        let path = root.join(relative);
        let original = std::fs::read_to_string(&path).expect("Spring demo");
        let offset = original.find("import ").expect("fixture imports");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(&root, serde_json::json!({".git":{}})).await;
        fs.insert_tree(path.parent().expect("package"), serde_json::json!({}))
            .await;
        fs.insert_file(path.clone(), original.as_bytes().to_vec())
            .await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let location = project
            .read_with(cx, |project, cx| project.find_project_path(&path, cx))
            .expect("path");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(location, None, true, window, cx)
            })
            .await
            .expect("open")
            .downcast::<Editor>()
            .expect("editor");
        let buffer = editor
            .read_with(&*cx, |editor, cx| editor.buffer().read(cx).as_singleton())
            .expect("buffer");
        cx.run_until_parked();
        let panel = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<QualityPanel>(window, cx)
            })
            .expect("panel");
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        let start = service.read_with(&*cx, |service, _| service.sequence);
        for part in ["import java.util.HashMap;\n"]
            .into_iter()
            .chain(std::iter::repeat_n(" ", 23))
        {
            buffer.update(cx, |buffer, cx| {
                let start = if part == " " { buffer.len() } else { offset };
                buffer.edit([(start..start, part)], None, cx);
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            service.read_with(&*cx, |service, _| service.sequence),
            start
        );
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(731));
        cx.run_until_parked();
        cx.condition(&service, |service, _| {
            !service.running && service.sequence > start
        })
        .await;
        let before = buffer.read_with(&*cx, |buffer, _| buffer.text());
        service.update_in(cx, |service, window, cx| {
            assert_eq!(service.last_error, None);
            assert_eq!(service.sequence, start + 1);
            assert!(service.discovery.is_none() && service.pending.is_empty());
            let file = service.results.get(&path).expect("real Sonar report");
            let index = file
                .issues
                .iter()
                .position(|issue| issue.rule == "java:S1128" && issue.message.contains("HashMap"))
                .expect("real unused import");
            assert!(service.java.files.get(&path).is_some_and(|report| {
                report
                    .groups
                    .iter()
                    .flatten()
                    .any(|evidence| evidence.rule == "java:S1128")
            }));
            eprintln!(
                "24 changes, 1 native Sonar dispatch, {} reports, S1128 fix",
                service.results.len()
            );
            service.preview_fix(path.clone(), file.stamp, index, 0, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(buffer.read_with(&*cx, |buffer, _| buffer.text()), before);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.condition(&service, |service, _| {
            !service.running && service.sequence > start + 1
        })
        .await;
        service.read_with(&*cx, |service, _| {
            assert_eq!(service.sequence, start + 2);
            assert!(service.timers.is_empty());
            assert!(service.pending.is_empty());
            assert_eq!(service.last_error, None);
            let report = service
                .results
                .get(&path)
                .expect("rechecked after confirming");
            assert!(
                !report
                    .issues
                    .iter()
                    .any(|item| item.rule == "java:S1128" && item.message.contains("HashMap"))
            );
        });
        assert!(!buffer.read_with(&*cx, |buffer, _| {
            buffer.text().contains("import java.util.HashMap;")
        }));
        buffer.update(cx, |buffer, cx| buffer.undo(cx).expect("undo"));
        assert_eq!(buffer.read_with(&*cx, |buffer, _| buffer.text()), before);
        assert_eq!(std::fs::read_to_string(&path).expect("original"), original);
        cx.run_until_parked();
        service.update(cx, |service, cx| service.cancel(cx));
    }

    #[gpui::test]
    #[ignore = "requires LUMA_TEST_QUALITY_BUNDLE pointing to an offline component bundle"]
    async fn code_quality_real_engine_tracks_agent_fix_and_undo(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;
        cx.executor().allow_parking();
        init_agent(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    update_rule(settings, "python:S139".into(), true);
                    settings
                        .project
                        .code_quality
                        .get_or_insert_default()
                        .automatic = Some(false);
                });
            })
        });
        let directory = tempfile::tempdir().expect("fixture");
        let path = directory.path().join("check.py");
        let code = "print('😀') # trailing comment\n";
        std::fs::write(&path, code).expect("fixture");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(directory.path(), serde_json::json!({"check.py": code}))
            .await;
        let project = Project::test(fs, [directory.path()], cx).await;
        let location = project
            .read_with(cx, |project, cx| project.find_project_path(&path, cx))
            .expect("file");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(location, None, true, window, cx)
            })
            .await
            .expect("open")
            .downcast::<Editor>()
            .expect("editor");
        let buffer = editor
            .read_with(&*cx, |editor, cx| editor.buffer().read(cx).as_singleton())
            .expect("buffer");
        cx.run_until_parked();
        let panel = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<QualityPanel>(window, cx)
            })
            .expect("panel");
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        service.update(cx, |service, cx| service.scan(Scope::Current, cx));
        cx.condition(&service, |service, _| !service.running).await;
        cx.run_until_parked();
        let index = service.read_with(&*cx, |service, _| {
            assert_eq!(service.last_error, None);
            service
                .results
                .get(&path)
                .expect("report")
                .issues
                .iter()
                .position(|issue| issue.rule == "python:S139")
                .expect("finding")
        });
        panel.update_in(cx, |panel, window, cx| {
            let position = panel
                .results
                .rows
                .iter()
                .position(|row| row.issue == Some(index))
                .expect("row");
            panel.select(position, true, window, cx);
            let row = panel.results.rows.get(position).expect("row").clone();
            panel.draft(&row, Intent::Fix, window, cx);
        });
        cx.run_until_parked();
        editor.update(cx, |editor, cx| {
            let range = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&editor.display_snapshot(cx))
                .range();
            assert_eq!(
                code.get(range.start.0..range.end.0),
                Some("# trailing comment")
            );
        });
        let id = service.read_with(&*cx, |service, cx| {
            let fix = service.tracked_fix.as_ref().expect("tracked fix");
            let (summary, snippet) = cx.global::<Drafts>().0.first().expect("draft");
            assert!(summary.contains(&fix.id) && snippet.contains("# trailing comment"));
            fix.id.clone()
        });
        let state = |cx: &gpui::VisualTestContext| {
            service.read_with(cx, |service, _| {
                let fix = service.tracked_fix.as_ref().expect("tracked fix");
                assert_eq!(fix.id, id);
                fix.state
            })
        };
        service.update(cx, QualityService::recheck_fix);
        cx.condition(&service, |service, _| !service.running).await;
        assert_eq!(state(cx), Recheck::Present);
        buffer.update(cx, |buffer, cx| {
            buffer.finalize_last_transaction();
            buffer.edit([(0..0, "# unrelated edit\n")], None, cx);
            buffer.finalize_last_transaction();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), Recheck::Stale);
        buffer.update(cx, |buffer, cx| buffer.undo(cx).expect("undo edit"));
        cx.run_until_parked();
        assert_eq!(state(cx), Recheck::Stale);
        service.update(cx, QualityService::recheck_fix);
        cx.condition(&service, |service, _| !service.running).await;
        assert_eq!(state(cx), Recheck::Present);
        let stamp = service.update_in(cx, |service, window, cx| {
            let stamp = service.results.get(&path).expect("rechecked").stamp;
            service.preview_fix(path.clone(), stamp, index, 0, window, cx);
            stamp
        });
        cx.run_until_parked();
        assert_eq!(state(cx), Recheck::Present);
        assert_eq!(buffer.read_with(&*cx, |buffer, _| buffer.text()), code);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.condition(&service, |service, _| {
            !service.running && service.sequence > stamp
        })
        .await;
        assert_eq!(state(cx), Recheck::Absent);
        service.read_with(&*cx, |service, _| assert_eq!(service.sequence, stamp + 1));
        service.update(cx, QualityService::recheck_fix);
        cx.condition(&service, |service, _| !service.running).await;
        assert_eq!(state(cx), Recheck::Absent);
        buffer.update(cx, |buffer, cx| {
            buffer.undo(cx).expect("undo");
            assert_eq!(buffer.text(), code);
        });
        cx.run_until_parked();
        assert_eq!(state(cx), Recheck::Stale);
        service.update(cx, QualityService::recheck_fix);
        cx.condition(&service, |service, _| !service.running).await;
        assert_eq!(state(cx), Recheck::Present);
        service.update(cx, |service, cx| {
            service.recheck_fix(cx);
            service.cancel(cx);
        });
        cx.run_until_parked();
        assert_eq!(state(cx), Recheck::Stopped);
    }

    #[gpui::test]
    async fn code_quality_toggle_returns_focus_before_the_next_command(cx: &mut TestAppContext) {
        let (mut cx, service) = crate::code_quality::inspection_actions::tests::setup(cx).await;
        cx.update(|_, cx| service.update(cx, QualityService::cancel));
        cx.update_workspace(|workspace, window, cx| {
            workspace
                .focus_panel::<QualityPanel>(window, cx)
                .expect("panel");
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, window, cx| {
            let editor = workspace.active_item_as::<Editor>(cx).expect("document");
            assert!(!workspace.toggle_panel_focus::<QualityPanel>(window, cx));
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn code_quality_scope_filters_and_details(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            crate::init(cx);
            editor::init(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("escape", menu::Cancel, None),
                gpui::KeyBinding::new("escape", editor::actions::Cancel, Some("Editor")),
            ]);
        });
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let panel = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.focus_panel::<QualityPanel>(window, cx)
            })
            .expect("Code Quality panel registered");
        let service = panel.read_with(&*cx, |panel, _| panel.service.clone());
        service.update(cx, |service, cx| {
            let current = PathBuf::from(util::path!("/root/a.py"));
            service.current = Some(current.clone());
            service.results.insert(
                current,
                FileResult {
                    issues: vec![
                        issue("python:S1", "INFO", "Remove unused variable"),
                        issue("python:S2", "MAJOR", "Repeated code"),
                    ],
                    ..Default::default()
                },
            );
            service.results.insert(
                PathBuf::from(util::path!("/other/a.py")),
                FileResult {
                    issues: vec![issue("other:S1", "INFO", "Remove unused variable")],
                    ..Default::default()
                },
            );
            cx.notify();
        });
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            assert_eq!((panel.results.files, panel.results.visible), (2, 3));
            panel.view = ReportView::Current;
            panel.refilter(cx);
            assert_eq!((panel.results.files, panel.results.total), (1, 2));
            panel.view = ReportView::All;
            panel.filters.values.insert(Filter::Source, "python".into());
            panel.refilter(cx);
            assert_eq!(panel.results.visible, 2);
            panel.filters.values.insert(Filter::Severity, "INFO".into());
            panel.refilter(cx);
            assert_eq!(panel.results.visible, 1);
            panel
                .filters
                .values
                .insert(Filter::Rule, "python:S2".into());
            panel.refilter(cx);
            assert_eq!(panel.results.visible, 0);
            panel
                .filters
                .values
                .insert(Filter::Rule, "python:S1".into());
            panel.refilter(cx);
            assert_eq!((panel.results.visible, panel.results.total), (1, 3));
            window.focus(&panel.focus, cx);
        });
        cx.simulate_keystrokes("/ p");
        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel
                    .search
                    .as_ref()
                    .expect("search")
                    .focus_handle(cx)
                    .is_focused(window)
            );
            assert_eq!(panel.filters.query, "p");
        });
        cx.dispatch_action(editor::actions::Cancel);
        cx.simulate_keystrokes("space");
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.focus.is_focused(window));
            assert_eq!(panel.filters.query, "p");
            assert!(panel.details);
            assert!(panel.issue_details(cx).is_some());
            assert_eq!(location([0, 2, 0, 3]), "1:3");
            panel.select(0, true, window, cx);
            assert_eq!(panel.results.rows.len(), 1);
            assert_eq!(panel.results.visible, 1);
            panel
                .search
                .as_ref()
                .expect("search editor")
                .update(cx, |editor, cx| {
                    editor.set_text("REPEATED", window, cx);
                });
        });
        cx.run_until_parked();
        panel.read_with(&*cx, |panel, cx| {
            assert_eq!((panel.results.visible, panel.results.total), (0, 3));
            assert_eq!(panel.button_status(cx).count, Some(PanelCount::Issues(3)));
            assert!(!panel.details);
        });
    }
}
