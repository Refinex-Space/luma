use super::*;
use crate::code_quality::{
    inspection_actions::JavaFixPlan,
    inspections::{Evidence, Origin, Report, Source},
};
use editor::actions::{InspectProject, OpenInspections, PreviewOrganizeImports};
use gpui::Task;
use lsp::{DiagnosticSeverity as Severity, LanguageServerId, NumberOrString};
use std::time::Duration;

pub(super) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &OpenInspections, window, cx| {
        if let Some(panel) = workspace.focus_panel::<QualityPanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.show_java(true, window, cx));
        }
    });
    workspace.register_action(|workspace, _: &InspectProject, window, cx| {
        if let Some(panel) = workspace.focus_panel::<QualityPanel>(window, cx) {
            panel.update(cx, |panel, cx| {
                panel.show_java(true, window, cx);
                panel.java_scan(Scope::Workspace, cx);
            });
        }
    });
    workspace.register_action(|workspace, _: &PreviewOrganizeImports, window, cx| {
        if let Some(panel) = workspace.focus_panel::<QualityPanel>(window, cx) {
            panel.update(cx, |panel, cx| {
                panel.show_java(true, window, cx);
                panel.plan(None, cx);
            });
        }
    });
}

type Target = (PathBuf, LanguageServerId, [u32; 4], Option<NumberOrString>);

#[derive(Clone)]
struct Visible {
    path: Arc<PathBuf>,
    report: Arc<Report>,
    group: usize,
    first: usize,
}

impl Visible {
    fn evidence(&self) -> Option<&Evidence> {
        self.report.groups.get(self.group)?.get(self.first)
    }
    fn current(&self, service: &QualityService) -> bool {
        service
            .java
            .files
            .get(self.path.as_ref())
            .is_some_and(|report| Arc::ptr_eq(report, &self.report))
    }
}

#[derive(Default)]
pub(super) struct View {
    pub(super) enabled: bool,
    rows: Vec<Visible>,
    total: usize,
    compiler: usize,
    sonar: usize,
    selected: usize,
    source: Option<Source>,
    severity: Option<Severity>,
    muted: BTreeSet<(PathBuf, String)>,
    include_muted: bool,
    refresh: Option<Task<()>>,
    request: Option<Task<()>>,
    plans: Vec<JavaFixPlan>,
    batch: bool,
    notice: Option<String>,
}

impl View {
    pub(super) fn stop(&mut self) {
        self.refresh = None;
        self.request = None;
        self.plans.clear();
        self.notice = None;
        self.rows.clear();
        self.total = 0;
        self.compiler = 0;
        self.sonar = 0;
    }

    fn muted(&self, evidence: &Evidence, path: &std::path::Path) -> bool {
        evidence.disabled
            || (!self.muted.is_empty()
                && self
                    .muted
                    .contains(&(path.to_path_buf(), evidence.rule.clone())))
    }

    fn matches(&self, evidence: &Evidence, path: &std::path::Path, query: &str) -> bool {
        (self.include_muted || !self.muted(evidence, path))
            && self.source.is_none_or(|source| source == evidence.source())
            && self
                .severity
                .is_none_or(|severity| severity == evidence.severity)
            && (query.is_empty()
                || evidence.rule.to_lowercase().contains(query)
                || evidence.message.to_lowercase().contains(query)
                || evidence.source().label().to_lowercase().contains(query))
    }
}

fn level(severity: Severity) -> (&'static str, IconName, Color) {
    match severity {
        Severity::ERROR => (ui::t("Error"), IconName::XCircle, Color::Error),
        Severity::WARNING => (ui::t("Warning"), IconName::Warning, Color::Warning),
        Severity::INFORMATION => (ui::t("Information"), IconName::Info, Color::Info),
        _ => (ui::t("Hint"), IconName::Info, Color::Muted),
    }
}

impl QualityPanel {
    pub(super) fn has_java(&self, cx: &App) -> bool {
        let service = self.service.read(cx);
        self.java.enabled
            || !service.java.files.is_empty()
            || service
                .current
                .as_deref()
                .is_some_and(|path| super::super::language_for(path) == Some("java"))
    }

    pub(super) fn show_java(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.java.stop();
        self.java.enabled = enabled;
        self.details = false;
        self.selection = None;
        self.view = if self
            .service
            .read(cx)
            .run
            .as_ref()
            .is_some_and(|run| run.java_only == enabled)
        {
            ReportView::Latest
        } else {
            ReportView::All
        };
        self.filters = Filters::default();
        if let Some(search) = &self.search {
            search.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        if enabled {
            self.service
                .update(cx, |service, cx| service.load_inspections(cx));
        }
        self.refilter(cx);
        window.focus(&self.focus, cx);
    }

    pub(super) fn refresh_java_view(&mut self, cx: &mut Context<Self>) {
        if self.service.read(cx).blocked(cx).is_some() {
            self.java.stop();
            self.details = false;
            cx.notify();
            return;
        }
        // A workspace scan may deliver many path notifications in one frame.
        // Coalesce repaints without postponing them indefinitely during typing.
        if self.java.refresh.is_none() {
            self.java.refresh = Some(cx.spawn(async move |panel, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                panel
                    .update(cx, |panel, cx| {
                        panel.java.refresh = None;
                        if panel.active && panel.java.enabled {
                            panel.rebuild_java(cx);
                        }
                    })
                    .ok();
            }));
        }
    }

    pub(super) fn rebuild_java(&mut self, cx: &mut Context<Self>) {
        if !self.java.plans.is_empty()
            && !self.service.update(cx, |service, cx| {
                self.java
                    .plans
                    .iter()
                    .all(|plan| plan.is_current(service, cx))
            })
        {
            self.java.plans.clear();
            self.java.notice =
                Some(ui::t("The Java file or its diagnostics changed. Refresh the preview").into());
        }
        let service = self.service.read(cx);
        let mut rows = Vec::new();
        let mut total = 0;
        let mut compiler = 0;
        let mut sonar = 0;
        let query = &self.filters.query;
        if service.blocked(cx).is_none() {
            for (path, report) in &service.java.files {
                if self.view == ReportView::Current && service.current.as_ref() != Some(path) {
                    continue;
                }
                let path_query =
                    if !query.is_empty() && path.to_string_lossy().to_lowercase().contains(query) {
                        ""
                    } else {
                        query.as_str()
                    };
                let path = Arc::new(path.clone());
                for (group, items) in report.groups.iter().enumerate() {
                    if let Some(run) = self.view.run(service)
                        && !service.results.get(path.as_ref()).is_some_and(|file| {
                            run.includes(&path, file.stamp)
                                && items.iter().any(|item| run.shows(&path, item.range))
                        })
                    {
                        continue;
                    }
                    total += 1;
                    for item in items {
                        match item.source() {
                            Source::Compiler => compiler += 1,
                            Source::Sonar => sonar += 1,
                        }
                    }
                    if let Some(first) = items
                        .iter()
                        .position(|evidence| self.java.matches(evidence, &path, path_query))
                    {
                        rows.push(Visible {
                            path: path.clone(),
                            report: report.clone(),
                            group,
                            first,
                        });
                    }
                }
            }
        }
        let selection = self.java.rows.get(self.java.selected).and_then(|previous| {
            rows.iter().position(|row| {
                previous.path == row.path
                    && previous
                        .evidence()
                        .zip(row.evidence())
                        .is_some_and(|(old, new)| {
                            old.rule == new.rule
                                && old.range == new.range
                                && old.message == new.message
                        })
            })
        });
        self.java.selected = selection.unwrap_or(0);
        if selection.is_none() {
            self.details = false;
        }
        self.java.rows = rows;
        self.java.total = total;
        self.java.compiler = compiler;
        self.java.sonar = sonar;
        cx.notify();
    }

    fn java_scan(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.java.notice = None;
        self.service
            .update(cx, |service, cx| service.scan_files(scope, true, cx));
    }

    fn plan(&mut self, target: Option<Target>, cx: &mut Context<Self>) {
        self.java.batch = target.is_none();
        self.java.plans.clear();
        self.java.notice = None;
        let task = self
            .service
            .update(cx, |service, cx| service.plan_java_fixes(target, cx));
        self.java.request = Some(cx.spawn(async move |panel, cx| {
            let result = task.await;
            panel
                .update(cx, |panel, cx| {
                    panel.java.request = None;
                    match result {
                        Ok(plans) if plans.is_empty() => {
                            panel.java.notice = Some(ui::t("No applicable edits").into())
                        }
                        Ok(plans) => panel.java.plans = plans,
                        Err(error) => panel.java.notice = Some(error.to_string()),
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }

    fn dismiss_preview(&mut self, cx: &mut Context<Self>) {
        self.java.plans.clear();
        self.java.request = None;
        self.java.notice = None;
        cx.notify();
    }

    fn apply(&mut self, choice: Option<usize>, cx: &mut Context<Self>) {
        let plans = match choice {
            Some(index) if !self.java.batch => {
                let Some(plan) = self.java.plans.get(index) else {
                    return;
                };
                std::slice::from_ref(plan)
            }
            None if self.java.batch => self.java.plans.as_slice(),
            _ => return,
        };
        if plans.is_empty() {
            return;
        }
        let result = self
            .service
            .update(cx, |service, cx| service.apply_java_plans(plans, cx));
        self.dismiss_preview(cx);
        self.java.notice = Some(match result {
            Ok(files) => format!("{} · {files}", ui::t("Files updated in memory")),
            Err(error) => error.to_string(),
        });
        cx.notify();
    }

    fn reveal_java(
        &self,
        row: &Visible,
        range: [u32; 4],
        actions: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.service.update(cx, |service, cx| {
            if row.current(service)
                && service.blocked(cx).is_none()
                && service.config(&row.path, cx).is_some()
            {
                service.reveal_with_actions(row.path.as_ref().clone(), range, actions, window, cx);
            }
        });
    }

    fn select_java(
        &mut self,
        index: usize,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.java.rows.get(index) else {
            return;
        };
        if !row.current(self.service.read(cx)) {
            return;
        }
        self.java.selected = index;
        self.details = true;
        self.java.notice = None;
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        window.focus(&self.focus, cx);
        if open && let Some(evidence) = row.evidence() {
            self.reveal_java(row, evidence.range, false, window, cx);
        }
        cx.notify();
    }

    pub(super) fn java_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if key == "escape" {
            self.dismiss_preview(cx);
            self.details = false;
            window.focus(&self.focus, cx);
        } else if !self.focus.is_focused(window)
            || self.java.request.is_some()
            || !self.java.plans.is_empty()
        {
            return;
        } else if key == "/"
            && let Some(search) = &self.search
        {
            window.focus(&search.focus_handle(cx), cx);
        } else {
            let next = match key {
                "up" => self.java.selected.saturating_sub(1),
                "down" => (self.java.selected + 1).min(self.java.rows.len().saturating_sub(1)),
                "home" => 0,
                "end" => self.java.rows.len().saturating_sub(1),
                "enter" | "space" => self.java.selected,
                _ => return,
            };
            self.select_java(next, key == "enter", window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn java_filters(&self, cx: &Context<Self>) -> impl IntoElement {
        let panel = cx.weak_entity();
        let source = self.java.source;
        let severity = self.java.severity;
        let include = self.java.include_muted;
        let label = match (source, severity) {
            (None, None) => ui::t("Filter").to_owned(),
            (Some(source), None) => source.label().to_owned(),
            (None, Some(severity)) => level(severity).0.to_owned(),
            (Some(source), Some(severity)) => format!("{} · {}", source.label(), level(severity).0),
        };
        PopoverMenu::new("java-filter")
            .trigger(
                Button::new("filter-java", label)
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .toggle_state(include || source.is_some() || severity.is_some())
                    .start_icon(Icon::new(IconName::Filter).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    let Some(panel) = panel.upgrade() else {
                        return menu;
                    };
                    menu = menu.header(ui::t("Source"));
                    for value in [None, Some(Source::Compiler), Some(Source::Sonar)] {
                        let panel = panel.clone();
                        menu = menu.toggleable_entry(
                            value.map_or(ui::t("All"), Source::label),
                            value == source,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                panel.update(cx, |this, cx| {
                                    this.java.source = value;
                                    this.refilter(cx);
                                });
                            },
                        );
                    }
                    menu = menu.separator().header(ui::t("Severity"));
                    for value in [
                        None,
                        Some(Severity::ERROR),
                        Some(Severity::WARNING),
                        Some(Severity::INFORMATION),
                        Some(Severity::HINT),
                    ] {
                        let panel = panel.clone();
                        menu = menu.toggleable_entry(
                            value.map_or(ui::t("All"), |value| level(value).0),
                            value == severity,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                panel.update(cx, |this, cx| {
                                    this.java.severity = value;
                                    this.refilter(cx);
                                });
                            },
                        );
                    }
                    menu.separator().toggleable_entry(
                        ui::t("Show muted findings"),
                        include,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            panel.update(cx, |this, cx| {
                                this.java.include_muted = !include;
                                this.refilter(cx);
                            });
                        },
                    )
                }))
            })
    }

    fn java_scan_menu(&self, compact: bool, cx: &Context<Self>) -> impl IntoElement {
        let panel = cx.weak_entity();
        // The same menu exposes inspection settings while analysis is unavailable.
        self.analysis_trigger(
            PopoverMenu::new("java-inspect-menu"),
            compact,
            ui::t("Inspect"),
            None,
        )
        .menu(move |window, cx| {
            Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                let Some(panel) = panel.upgrade() else {
                    return menu;
                };
                let reason = panel.read(cx).service.read(cx).blocked(cx);
                for (label, scope) in [
                    (Scope::Visible.label(), Scope::Visible),
                    (ui::t("Current File"), Scope::Current),
                    (ui::t("Open Java files"), Scope::Open),
                    (Scope::Changes.label(), Scope::Changes),
                    (Scope::Affected.label(), Scope::Affected),
                    (ui::t("Java files in workspace"), Scope::Workspace),
                ] {
                    let panel = panel.clone();
                    menu = menu.item(
                        ui::ContextMenuEntry::new(label)
                            .when_some(reason, |entry, reason| entry.disabled_with_reason(reason))
                            .handler(move |_, cx| {
                                panel.update(cx, |this, cx| this.java_scan(scope.clone(), cx))
                            }),
                    );
                }
                menu = menu.separator().action(
                    ui::t("Java Quality and Security"),
                    Box::new(crate::code_quality::ShowJavaQuality),
                );
                let plans = panel.clone();
                menu = menu.separator().entry(
                    ui::t("Preview organize imports in open files"),
                    None,
                    move |_, cx| plans.update(cx, |this, cx| this.plan(None, cx)),
                );
                let disabled = disabled_rules(cx)
                    .filter(|key| key.starts_with("java:") || key.starts_with("jdtls:"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if !disabled.is_empty() {
                    menu = menu.submenu(ui::t("Enable rule"), move |mut menu, _, _| {
                        for key in disabled.clone() {
                            let panel = panel.clone();
                            menu = menu.entry(key.clone(), None, move |_, cx| {
                                panel.update(cx, |this, cx| {
                                    this.set_rule_enabled(key.clone(), true, cx)
                                })
                            });
                        }
                        menu
                    });
                }
                menu
            }))
        })
    }

    fn java_toolbar(&self, compact: bool, cx: &Context<Self>) -> impl IntoElement {
        let service = self.service.read(cx);
        let busy = service.activity() == PanelActivity::Running;
        let current = self.view == ReportView::Current;
        let filters = h_flex()
            .gap_1()
            .min_w_0()
            .flex_1()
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
            .child(self.java_filters(cx));
        let mut bar = ui::tool_window_header(ui::t("Java Inspections"), cx)
            .child(
                IconButton::toolbar("quality-back", IconName::ArrowLeft, ui::t("Code Quality"))
                    .on_click(cx.listener(|this, _, window, cx| this.show_java(false, window, cx))),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .when(compact, |title| title.flex_1())
                    .child(
                        Label::new(ui::t("Java Inspections"))
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .truncate(),
                    ),
            )
            .when(service.run.is_some(), |bar| bar.child(self.scope_menu(cx)))
            .when(service.run.is_none(), |bar| {
                bar.child(
                    Button::new("java-current", ui::t("Current File"))
                        .toggle_state(current)
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.view = if current {
                                ReportView::All
                            } else {
                                ReportView::Current
                            };
                            this.refilter(cx);
                        })),
                )
            });
        let second = if compact {
            Some(filters.w_full().flex_none().px_2().py_1())
        } else {
            bar = bar.child(filters);
            None
        };
        v_flex()
            .w_full()
            .flex_none()
            .child(
                bar.when(!busy, |bar| bar.child(self.java_scan_menu(compact, cx)))
                    .when(busy, |bar| bar.child(self.cancel_analysis(cx)))
                    .child(self.hide_button(cx)),
            )
            .children(second)
    }

    fn java_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.java.rows.get(index)?;
        let service = self.service.read(cx);
        if !row.current(service) || service.config(&row.path, cx).is_none() {
            return None;
        }
        let evidence = row.evidence()?;
        let (label, icon, color) = level(evidence.severity);
        let count = row
            .report
            .groups
            .get(row.group)?
            .iter()
            .filter(|item| self.java.include_muted || !self.java.muted(item, &row.path))
            .count();
        let source = if count > 1 {
            "JDT LS + SonarLint"
        } else {
            evidence.source().label()
        };
        let path = service.display_path(&row.path, cx);
        let file = row.path.file_name()?.to_string_lossy();
        let line = location(evidence.range);
        let tooltip = format!(
            "{label} · {source} · {}\n{path}:{line}\n{}",
            evidence.rule, evidence.message
        );
        let original = row.clone();
        Some(
            ListItem::new(("java-problem", index))
                .inset(true)
                .height(rems_from_px(44_f32))
                .aria_role(gpui::Role::Button)
                .aria_label(tooltip.clone())
                .tooltip(Tooltip::text(tooltip))
                .toggle_state(self.java.selected == index)
                .start_slot(Icon::new(icon).color(color).size(IconSize::Small))
                .child(
                    v_flex()
                        .min_w_0()
                        .w_full()
                        .child(
                            Label::new(evidence.message.clone())
                                .size(LabelSize::Small)
                                .truncate(),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    Label::new(format!("{file}:{line}"))
                                        .color(Color::Muted)
                                        .size(LabelSize::XSmall)
                                        .truncate(),
                                )
                                .child(
                                    Label::new(source)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                )
                                .child(
                                    Label::new(evidence.rule.clone())
                                        .color(Color::Muted)
                                        .size(LabelSize::XSmall)
                                        .truncate(),
                                ),
                        ),
                )
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if this.java.rows.get(index).is_some_and(|row| {
                            row.group == original.group
                                && Arc::ptr_eq(&row.report, &original.report)
                        }) {
                            this.select_java(index, event.click_count() >= 2, window, cx);
                        }
                    }),
                )
                .into_any_element(),
        )
    }

    fn java_details(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.java.rows.get(self.java.selected)?;
        let service = self.service.read(cx);
        if !row.current(service) || service.config(&row.path, cx).is_none() {
            return None;
        }
        let items = row.report.groups.get(row.group)?;
        let path = service.display_path(&row.path, cx);
        let mut details = v_flex()
            .id(("java-details", self.java.selected))
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .px_2()
            .py_1()
            .gap_2()
            .border_l_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("close-java-details", IconName::ArrowLeft)
                            .aria_label(ui::t("Back"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.details = false;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("java-inspection-path")
                            .min_w_0()
                            .child(
                                Label::new(path.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .tooltip(Tooltip::text(path)),
                    ),
            );
        if items.iter().any(Evidence::implicit_usage) {
            details = details.child(
                Label::new(ui::t(
                    "Frameworks, tests or reflection may use this declaration.",
                ))
                .color(Color::Warning)
                .size(LabelSize::Small),
            );
        }
        for (index, item) in items.iter().enumerate() {
            if !self.java.include_muted && self.java.muted(item, &row.path) {
                continue;
            }
            let range = item.range;
            let open = row.clone();
            let actions = row.clone();
            let (_, icon, color) = level(item.severity);
            let label = if item.source() == Source::Compiler {
                level(item.severity).0
            } else {
                &item.original_level
            };
            details = details
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child(Icon::new(icon).size(IconSize::Small).color(color))
                        .child(
                            Label::new(item.source().label())
                                .weight(gpui::FontWeight::MEDIUM)
                                .size(LabelSize::Small),
                        )
                        .child(
                            Label::new(item.rule.clone())
                                .size(LabelSize::Small)
                                .color(Color::Accent),
                        )
                        .child(
                            Label::new(label.to_owned())
                                .size(LabelSize::Small)
                                .color(color),
                        )
                        .child(
                            Button::new(("java-jump", index), location(range))
                                .tab_index(0_isize)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.reveal_java(&open, range, false, window, cx)
                                })),
                        ),
                )
                .child(Label::new(item.message.clone()).size(LabelSize::Small));
            let mut buttons = h_flex().gap_1().flex_wrap();
            match &item.origin {
                Origin::Jdt { server, code } => {
                    let preview = row.clone();
                    let target = (row.path.as_ref().clone(), *server, range, code.clone());
                    buttons = buttons.child(
                        Button::new(("jdt-fix", index), ui::t("Preview quick fixes"))
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if preview.current(this.service.read(cx)) {
                                    this.plan(Some(target.clone()), cx);
                                }
                            })),
                    );
                }
                Origin::Sonar {
                    stamp,
                    index: issue_index,
                } => {
                    let file = service
                        .results
                        .get(row.path.as_ref())
                        .filter(|file| file.stamp == *stamp)?;
                    let issue = file.issues.get(*issue_index)?;
                    let issue_index = *issue_index;
                    let stamp = *stamp;
                    if let Some(reason) = &file.degraded {
                        details = details.child(
                            Label::new(format!("{} · {reason}", ui::t("Limited analysis")))
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        );
                    }
                    details = details.child(
                        Label::new(format!("{} · {}", issue.kind, issue.name))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                    for (fix, action) in issue.fixes.iter().enumerate() {
                        let row = row.clone();
                        buttons = buttons.child(
                            Button::new(("java-sonar-fix", fix), action.message.clone())
                                .tab_index(0_isize)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.service.update(cx, |service, cx| {
                                        if row.current(service) {
                                            service.preview_fix(
                                                row.path.as_ref().clone(),
                                                stamp,
                                                issue_index,
                                                fix,
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                })),
                        );
                    }
                }
            }
            buttons = buttons.child(
                Button::new(("java-intentions", index), ui::t("Editor actions"))
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.reveal_java(&actions, range, true, window, cx)
                    })),
            );
            if item.can_suppress() {
                let key = (row.path.as_ref().clone(), item.rule.clone());
                let muted = self.java.muted.contains(&key);
                let rule = item.rule.clone();
                let enabled = item.disabled;
                buttons = buttons
                    .when(!enabled, |bar| {
                        bar.child(
                            Button::new(
                                ("java-mute", index),
                                if muted {
                                    ui::t("Unmute in file")
                                } else {
                                    ui::t("Mute in file")
                                },
                            )
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text(ui::t(
                                "Only in this inspection view for this session",
                            )))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if !this.java.muted.remove(&key) {
                                        this.java.muted.insert(key.clone());
                                    }
                                    this.refilter(cx);
                                },
                            )),
                        )
                    })
                    .child(
                        Button::new(
                            ("java-rule", index),
                            if enabled {
                                ui::t("Enable rule")
                            } else {
                                ui::t("Disable rule for user")
                            },
                        )
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text(if item.source() == Source::Compiler {
                            ui::t("Affects the Java inspection list only")
                        } else {
                            ui::t("Code Quality Settings")
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_rule_enabled(rule.clone(), enabled, cx)
                        })),
                    );
            }
            details = details.child(buttons);
            for (related_index, (message, position)) in item.related.iter().enumerate() {
                let row = row.clone();
                details = details.child(
                    h_flex()
                        .gap_1()
                        .when_some(*position, |line, range| {
                            line.child(
                                Button::new(
                                    format!("java-related-{index}-{related_index}"),
                                    location(range),
                                )
                                .tab_index(0_isize)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.reveal_java(&row, range, false, window, cx)
                                    },
                                )),
                            )
                        })
                        .child(
                            Label::new(message.clone())
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ),
                );
            }
        }
        Some(details.into_any_element())
    }

    fn java_preview(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut body = v_flex()
            .id("java-preview")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .gap_1()
            .p_2();
        for (index, plan) in self.java.plans.iter().enumerate() {
            let path = self.service.read(cx).display_path(&plan.path, cx);
            body = body
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Label::new(plan.title.clone())
                                .weight(gpui::FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(
                            Label::new(if plan.edit_count == 1 {
                                path
                            } else {
                                format!("{path} · {} {}", plan.edit_count, ui::t("edits"))
                            })
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                        )
                        .when(!self.java.batch, |line| {
                            line.child(
                                Button::new(("apply-java-fix", index), ui::t("Apply"))
                                    .tab_index(0_isize)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply(Some(index), cx)
                                    })),
                            )
                        }),
                )
                .child(Label::new(plan.preview.clone()).size(LabelSize::Small));
        }
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .child(
                        Label::new(if self.java.request.is_some() {
                            ui::t("Loading Java edits…")
                        } else {
                            ui::t("Review changes before applying")
                        })
                        .truncate(),
                    )
                    .child(div().flex_1())
                    .when(self.java.batch && !self.java.plans.is_empty(), |bar| {
                        bar.child(
                            Button::new(
                                "apply-imports",
                                format!(
                                    "{} ({})",
                                    ui::t("Apply to open files"),
                                    self.java.plans.len()
                                ),
                            )
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| this.apply(None, cx))),
                        )
                    })
                    .child(
                        Button::new("cancel-java-preview", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_preview(cx))),
                    ),
            )
            .child(body)
    }

    pub(super) fn java_content(&self, compact: bool, cx: &Context<Self>) -> Div {
        let service = self.service.read(cx);
        let root = v_flex()
            .size_full()
            .bg(cx.theme().colors().panel_background);
        if service.blocked(cx).is_none()
            && (!self.java.plans.is_empty() || self.java.request.is_some())
        {
            return root.child(self.java_preview(cx));
        }
        let details = (self.details && service.blocked(cx).is_none())
            .then(|| self.java_details(cx))
            .flatten();
        let mut body = h_flex()
            .min_h_0()
            .flex_1()
            .w_full()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant);
        if !compact || details.is_none() {
            if self.java.rows.is_empty() || service.blocked(cx).is_some() {
                let message = service.blocked(cx).unwrap_or_else(|| {
                    if let Some(run) = self.view.run(service) {
                        match run.activity() {
                            PanelActivity::Failed => return ui::t("Analysis failed"),
                            PanelActivity::Stopped => return ui::t("Inspection stopped"),
                            PanelActivity::Incomplete => {
                                return ui::t("Inspection coverage is incomplete");
                            }
                            PanelActivity::Running => return ui::t("Analyzing…"),
                            PanelActivity::Idle => return ui::t("No eligible files"),
                            _ if self.java.total == 0 => {
                                return ui::t("No issues in this inspection scope");
                            }
                            _ => {}
                        }
                    }
                    if self.java.total > 0 {
                        ui::t("No matching issues")
                    } else if service.activity() == PanelActivity::Running {
                        ui::t("Analyzing…")
                    } else {
                        ui::t("No Java findings reported. Open a Java file or run an inspection.")
                    }
                });
                body = body.justify_center().px_2().child(
                    Label::new(message)
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                );
            } else {
                body = body.child(
                    uniform_list(
                        "java-inspections",
                        self.java.rows.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|index| {
                                    this.java_row(index, cx).unwrap_or_else(|| {
                                        div().h(rems_from_px(44_f32)).into_any_element()
                                    })
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_w_0()
                    .h_full(),
                );
            }
        }
        let status = if let Some(reason) = service.blocked(cx) {
            reason.to_owned()
        } else if let Some(notice) = &self.java.notice {
            notice.clone()
        } else if self.java.total > 0
            && !service.running
            && service.discovery.is_none()
            && (service.status.is_empty()
                || service.status == ui::t("Waiting for analysis")
                || service.status == ui::t("Ready"))
        {
            format!(
                "JDT LS {}  ·  SonarLint {}",
                self.java.compiler, self.java.sonar
            )
        } else {
            service.status_text(cx).to_owned()
        };
        let status = self.inspection_status(service, &status);
        let activity = self
            .view
            .run(service)
            .map_or_else(|| service.activity(), Run::activity);
        root.child(self.java_toolbar(compact, cx))
            .child(body.children(details))
            .child(self.status_bar(
                status,
                format!("{} / {}", self.java.rows.len(), self.java.total),
                activity,
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_quality::{
        FileResult, inspection_actions::tests::setup, inspections::tests::replay,
    };
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use language::Buffer;
    use serde_json::json;

    fn buffer(cx: &mut EditorLspTestContext) -> Entity<Buffer> {
        cx.update_editor(|editor, _, cx| editor.buffer().read(cx).as_singleton().expect("document"))
    }

    fn report(cx: &mut EditorLspTestContext, diagnostics: Vec<lsp::Diagnostic>) {
        cx.lsp
            .notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
                uri: cx.buffer_lsp_url.clone(),
                version: None,
                diagnostics,
            });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(70));
        cx.run_until_parked();
    }

    fn open(cx: &mut EditorLspTestContext) -> Entity<QualityPanel> {
        let workspace = cx.workspace.clone();
        cx.dispatch_action(OpenInspections);
        cx.run_until_parked();
        cx.update(|_, cx| {
            workspace
                .read(cx)
                .panel::<QualityPanel>(cx)
                .expect("inspection panel")
        })
    }

    #[gpui::test]
    async fn java_inspections_reconcile_both_publish_orders_and_restore_after_clear(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        let path = cx.buffer_lsp_url.to_file_path().expect("local Java file");
        let buffer = buffer(&mut cx);
        let capture = replay("sameRange");
        let mut diagnostics = capture.diagnostics;
        for diagnostic in &mut diagnostics {
            diagnostic.range = super::super::super::lsp_range([0, 7, 0, 21]);
        }
        let mut issues = capture.issues;
        for issue in &mut issues {
            issue.range = [0, 7, 0, 21];
        }
        let panel = open(&mut cx);
        for sonar_first in [true, false] {
            report(&mut cx, vec![]);
            if !sonar_first {
                report(&mut cx, diagnostics.clone());
            }
            cx.update(|_, cx| {
                service.update(cx, |service, cx| {
                    let result = FileResult {
                        issues: issues.clone(),
                        stamp: 42,
                        buffer: Some((buffer.entity_id(), buffer.read(cx).version())),
                        ..Default::default()
                    };
                    service.results.insert(path.clone(), result);
                    service.refresh_java_report(&path, false, cx);
                    service.publish(&path, &issues, cx).expect("publish Sonar");
                    cx.notify();
                });
            });
            if sonar_first {
                report(&mut cx, diagnostics.clone());
            }
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(70));
            cx.run_until_parked();
            cx.update(|window, cx| {
                let published = buffer.read(cx).buffer_diagnostics(None);
                assert_eq!(
                    published.iter().filter(|d| d.diagnostic.is_primary).count(),
                    2
                );
                panel.update(cx, |panel, cx| {
                    assert!(panel.java.enabled);
                    assert_eq!(panel.java.rows.len(), 2);
                    assert_eq!(panel.java.total, 2);
                    panel.select_java(0, false, window, cx);
                    assert!(panel.java_details(cx).is_some());
                    panel.java.source = Some(Source::Compiler);
                    panel.rebuild_java(cx);
                    assert_eq!(panel.java.rows.len(), 1);
                    panel.java.severity = Some(Severity::ERROR);
                    panel.rebuild_java(cx);
                    assert!(panel.java.rows.is_empty());
                    panel.java.source = Some(Source::Sonar);
                    panel.java.severity = None;
                    panel.rebuild_java(cx);
                    assert_eq!(panel.java.rows.len(), 2);
                    panel.java.muted.insert((path.clone(), "java:S117".into()));
                    panel.rebuild_java(cx);
                    assert_eq!(panel.java.rows.len(), 1);
                    panel.java.include_muted = true;
                    panel.rebuild_java(cx);
                    assert_eq!(panel.java.rows.len(), 2);
                    panel.java.include_muted = false;
                    panel.java.muted.clear();
                    panel.java.source = None;
                });
            });
            report(&mut cx, vec![]);
            cx.update(|_, cx| {
                let server = service.read(cx).server;
                assert_eq!(buffer.read(cx).buffer_diagnostics(Some(server)).len(), 2);
                service.update(cx, |service, cx| service.invalidate(&path, cx));
            });
        }
    }

    #[gpui::test]
    async fn java_inspections_withdraw_compiler_only_reports_when_file_becomes_ignored(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        let path = cx.buffer_lsp_url.to_file_path().expect("file");
        let panel = open(&mut cx);
        let mut issues = replay("sameRange").diagnostics;
        for issue in &mut issues {
            issue.range = crate::code_quality::lsp_range([0, 7, 0, 21]);
        }
        report(&mut cx, issues);
        let project = cx.update(|_, cx| {
            assert_eq!(panel.read(cx).java.rows.len(), 1);
            assert!(service.read(cx).results.is_empty());
            service.read(cx).project.clone()
        });
        let fs = cx.update(|_, cx| project.read(cx).fs().clone());
        fs.as_fake()
            .insert_file(
                EditorLspTestContext::root_path().join(".gitignore"),
                b"*.java\n".to_vec(),
            )
            .await;
        cx.run_until_parked();
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| workspace.read(cx).worktree_scans_complete(cx))
            .await;
        cx.executor().advance_clock(Duration::from_millis(90));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let location = project
                .read(cx)
                .project_path_for_absolute_path(&path, cx)
                .expect("path");
            assert!(
                project
                    .read(cx)
                    .entry_for_path(&location, cx)
                    .is_none_or(|entry| entry.is_ignored)
            );
            assert!(service.read(cx).config(&path, cx).is_none());
            assert!(!service.read(cx).java.files.contains_key(&path));
            assert!(panel.read(cx).java.rows.is_empty());
        });
    }

    #[gpui::test]
    async fn java_inspections_batch_cancel_and_rapid_edits_touch_one_document(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        let path = cx.buffer_lsp_url.to_file_path().expect("file");
        let buffer = buffer(&mut cx);
        let root = EditorLspTestContext::root_path();
        let fs = cx.update(|_, cx| service.read(cx).project.read(cx).fs().clone());
        fs.as_fake()
            .insert_tree(
                root.join("more").as_path(),
                json!({
                    "Second.java":"", "Third.java":"", "other.py":"", "target":{"Generated.java":""}
                }),
            )
            .await;
        cx.run_until_parked();
        // Hold the consumer busy to inspect the actual queue at each timer boundary
        // without launching an external analyzer in a deterministic unit test.
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                service.cancel(cx);
                service.running = true;
            })
        });
        for _ in 0..24 {
            cx.update(|_, cx| buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx)));
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(20));
        }
        cx.update(|_, cx| {
            let current = service.read(cx);
            assert!(current.pending.is_empty() && current.discovery.is_none());
            assert_eq!(current.timers.len(), 1);
            assert!(current.java_pending(&path));
        });
        cx.executor().advance_clock(Duration::from_millis(731));
        cx.run_until_parked();
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                assert_eq!(service.pending.len(), 1);
                assert_eq!(service.pending.front(), Some(&path));
                assert!(service.timers.is_empty());
                eprintln!(
                    "24 edits at 20 ms intervals, 1 local pending document, 0 workspace traversals"
                );
                service.cancel(cx);
                service.scan_files(Scope::Workspace, true, cx);
                assert!(service.discovery.is_some());
                service.cancel(cx);
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                assert!(
                    service.pending.is_empty() && !service.running && service.discovery.is_none()
                );
                service.running = true;
                service.scan_files(Scope::Workspace, true, cx);
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                assert_eq!(service.pending.len(), 3, "Java only, no build output");
                service.cancel(cx);
                assert!(service.pending.is_empty() && !service.running);
            })
        });
    }
}
