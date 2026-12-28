use super::{QualityService, ShowJavaQuality, panel};
use editor::{Editor, EditorEvent, SelectionEffects, actions::OpenInspections, scroll::Autoscroll};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, PathPromptOptions,
    ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, canvas, uniform_list,
};
use project::java_quality::{Category, Evidence, Finding, Level, QualityReport, Site, Tool};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use text::OffsetRangeExt as _;
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn register(
    workspace: &mut Workspace,
    service: Entity<QualityService>,
    _: &mut Window,
    _: &mut Context<Workspace>,
) {
    workspace.register_action(move |workspace, _: &ShowJavaQuality, window, cx| {
        service.update(cx, |service, cx| service.show_review(cx));
        if let Some(item) = workspace.item_of_type::<Review>(cx) {
            workspace.activate_item(&item, true, true, window, cx);
        } else {
            let item = cx.new(|cx| Review::new(service.clone(), window, cx));
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        }
    });
}

fn severity(level: Level) -> (&'static str, IconName, Color) {
    match level {
        Level::Blocker => (ui::t("Blocker"), IconName::XCircleFilled, Color::Error),
        Level::Critical => (ui::t("Critical"), IconName::XCircle, Color::Error),
        Level::Major => (ui::t("Major"), IconName::Warning, Color::Warning),
        Level::Minor => (ui::t("Minor"), IconName::Info, Color::Info),
        Level::Info => (ui::t("Information"), IconName::Info, Color::Muted),
    }
}

fn category(value: Category) -> &'static str {
    match value {
        Category::Correctness => ui::t("Correctness"),
        Category::Style => ui::t("Code style"),
        Category::Security => ui::t("Potential security risk"),
        Category::Dependency => ui::t("Dependency risk"),
        Category::Resource => ui::t("Resource management"),
        Category::Concurrency => ui::t("Concurrency"),
        Category::Privacy => ui::t("Potential data exposure"),
        Category::Configuration => ui::t("Build configuration"),
    }
}

fn configurable(rule: &str) -> bool {
    matches!(
        rule.split_once(':'),
        Some(("java" | "spotbugs" | "pmd" | "checkstyle" | "dependency-check" | "local", key))
            if !key.is_empty()
    )
}

fn relative_path<'a>(path: &'a Path, roots: &[PathBuf]) -> &'a Path {
    if !path.is_absolute() {
        return path;
    }
    roots
        .iter()
        .filter(|root| path.starts_with(root))
        .filter_map(|root| path.strip_prefix(root.parent()?).ok())
        .min_by_key(|path| path.as_os_str().len())
        .unwrap_or_else(|| Path::new(path.file_name().unwrap_or_default()))
}

fn location(site: &Site, roots: &[PathBuf]) -> String {
    let [row, column, ..] = site.range;
    format!(
        "{}:{}:{}",
        relative_path(&site.path, roots).display(),
        row.saturating_add(1),
        column.saturating_add(1)
    )
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Filters {
    source: Option<Tool>,
    severity: Option<Level>,
    category: Option<Category>,
    uncertain: bool,
}

#[derive(Clone, Copy)]
struct Row {
    finding: usize,
    evidence: usize,
}

fn source_names(finding: &Finding) -> String {
    let mut names = Vec::new();
    for item in &finding.evidence {
        let name = item.tool.label();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(" · ")
}

impl Filters {
    fn matches(self, report: &QualityReport, query: &str, roots: &[PathBuf]) -> Vec<Row> {
        report
            .findings
            .iter()
            .enumerate()
            .filter(|(_, finding)| {
                self.category.is_none_or(|value| value == finding.category)
                    && (!self.uncertain || finding.site.is_none())
            })
            .filter_map(|(index, finding)| {
                // A tool and a severity must describe the same piece of evidence.
                // Never promote the first analyzer's message over the matching one.
                let evidence = finding.evidence.iter().position(|item| {
                    self.source.is_none_or(|source| source == item.tool)
                        && self.severity.is_none_or(|level| level == item.level)
                        && query.split_whitespace().all(|word| {
                            let contains = |text: &str| text.to_lowercase().contains(word);
                            contains(&item.rule)
                                || contains(item.tool.label())
                                || contains(&item.message)
                                || contains(&finding.module)
                                || finding.dependency.as_deref().is_some_and(contains)
                                || finding
                                    .site
                                    .as_ref()
                                    .is_some_and(|site| contains(&location(site, roots)))
                                || contains(&item.scope)
                                || contains(&item.original_level)
                                || contains(severity(item.level).0)
                                || contains(category(finding.category))
                                || item.version.as_deref().is_some_and(contains)
                                || item.suggestion.as_deref().is_some_and(contains)
                                || item.detail.iter().any(|detail| contains(detail))
                                || item.report.as_ref().is_some_and(|path| {
                                    contains(&relative_path(path, roots).to_string_lossy())
                                })
                        })
                })?;
                Some(Row {
                    finding: index,
                    evidence,
                })
            })
            .collect()
    }

    fn labels(self) -> Vec<&'static str> {
        [
            self.source.map(|tool| tool.label()),
            self.severity.map(|level| severity(level).0),
            self.category.map(category),
            self.uncertain.then(|| ui::t("Unverified location")),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

fn same_finding(previous: &Finding, next: &Finding) -> bool {
    previous.module == next.module
        && previous.category == next.category
        && previous.dependency == next.dependency
        && match (&previous.site, &next.site) {
            (Some(left), Some(right)) => left.path == right.path && left.range == right.range,
            (None, None) => true,
            _ => false,
        }
        && previous.evidence.first().is_some_and(|old| {
            next.evidence.iter().any(|new| {
                old.tool == new.tool && old.rule == new.rule && old.message == new.message
            })
        })
}

struct Review {
    service: Entity<QualityService>,
    focus: FocusHandle,
    search: Entity<Editor>,
    query: String,
    filters: Filters,
    compact: bool,
    details: bool,
    report: Option<Arc<QualityReport>>,
    roots: Vec<PathBuf>,
    rows: Vec<Row>,
    selected: usize,
    evidence_offset: usize,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    searching: Option<Task<()>>,
    opening: Option<Task<()>>,
    file_task: Option<Task<()>>,
    error: Option<String>,
    exported: bool,
}

impl Review {
    fn new(service: Entity<QualityService>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            let mut search = Editor::single_line(window, cx);
            search.set_placeholder_text(ui::t("Search issues, rules or files…"), window, cx);
            search
        });
        cx.subscribe(&search, |this, editor, event, cx| {
            if let EditorEvent::BufferEdited = event {
                let query = editor.read(cx).text(cx).trim().to_lowercase();
                if this.query != query {
                    this.query = query;
                    this.filter(None, cx);
                }
            }
        })
        .detach();
        cx.observe_in(&service, window, |this, _, window, cx| {
            this.sync(window, cx);
            cx.notify();
        })
        .detach();
        cx.on_release(|this, cx| {
            this.service.update(cx, |service, _| service.close_review());
        })
        .detach();
        let mut view = Self {
            service,
            focus: cx.focus_handle(),
            search,
            query: String::new(),
            filters: Filters::default(),
            compact: false,
            details: false,
            report: None,
            roots: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            evidence_offset: 0,
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            searching: None,
            opening: None,
            file_task: None,
            error: None,
            exported: false,
        };
        view.sync(window, cx);
        view
    }

    fn current(&self, cx: &App) -> Option<&Arc<QualityReport>> {
        let service = self.service.read(cx);
        let report = self.report.as_ref()?;
        Arc::ptr_eq(report, &service.review_snapshot(cx)?).then_some(report)
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.service.read(cx);
        if service.blocked(cx).is_some() {
            self.report = None;
            self.roots.clear();
            self.rows.clear();
            self.selected = 0;
            self.details = false;
            self.searching = None;
            self.opening = None;
            self.file_task = None;
            self.error = None;
            self.exported = false;
            self.clear_filters(window, cx);
            return;
        }
        let report = service.review_snapshot(cx);
        if matches!((&self.report, &report), (None, None))
            || self
                .report
                .as_ref()
                .zip(report.as_ref())
                .is_some_and(|(old, new)| Arc::ptr_eq(old, new))
        {
            return;
        }
        let restore = self
            .rows
            .get(self.selected)
            .and_then(|row| self.report.as_ref()?.findings.get(row.finding))
            .and_then(|old| {
                report
                    .as_ref()?
                    .findings
                    .iter()
                    .position(|new| same_finding(old, new))
            });
        self.roots = service
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| tree.read(cx).abs_path().to_path_buf())
            .collect();
        self.report = report;
        self.exported = false;
        self.filter(restore, cx);
    }

    fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filters = Filters::default();
        self.query.clear();
        if !self.search.read(cx).is_empty(cx) {
            self.search
                .update(cx, |editor, cx| editor.clear(window, cx));
        }
        self.filter(None, cx);
    }

    fn filter(&mut self, restore: Option<usize>, cx: &mut Context<Self>) {
        self.searching = None;
        self.opening = None;
        self.rows.clear();
        self.selected = 0;
        self.evidence_offset = 0;
        if restore.is_none() {
            self.details = false;
            self.detail_scroll.set_offset(Default::default());
        }
        cx.notify();
        let Some(report) = self.current(cx).cloned() else {
            return;
        };
        let filters = self.filters;
        if self.query.is_empty() {
            self.finish_search(filters.matches(&report, "", &self.roots), restore);
            return;
        }
        let query = self.query.clone();
        let roots = self.roots.clone();
        self.searching = Some(cx.spawn(async move |view, cx| {
            let rows = cx
                .background_spawn({
                    let report = report.clone();
                    async move { filters.matches(&report, &query, &roots) }
                })
                .await;
            view.update(cx, |this, cx| {
                this.searching = None;
                if this
                    .current(cx)
                    .is_some_and(|current| Arc::ptr_eq(current, &report))
                {
                    this.finish_search(rows, restore);
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn finish_search(&mut self, rows: Vec<Row>, restore: Option<usize>) {
        let position = restore.and_then(|id| rows.iter().position(|row| row.finding == id));
        self.selected = position.unwrap_or(0);
        self.details &= position.is_some();
        self.rows = rows;
        if !self.rows.is_empty() {
            self.list_scroll
                .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        }
    }

    fn select(&mut self, position: usize, details: bool, cx: &mut Context<Self>) {
        if self.rows.get(position).is_none() || self.current(cx).is_none() {
            return;
        }
        self.details = details;
        if self.selected != position {
            self.opening = None;
            self.evidence_offset = 0;
            self.detail_scroll.set_offset(Default::default());
            self.selected = position;
        }
        self.list_scroll
            .scroll_to_item(position, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.opening = None;
        self.details = false;
        self.focus.focus(window, cx);
        self.list_scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum Analysis {
    Scan,
    Refresh,
    Cancel,
}

impl Review {
    fn analyze(&mut self, command: Analysis, cx: &mut Context<Self>) {
        if self.service.read(cx).blocked(cx).is_some() {
            return;
        }
        self.error = None;
        self.exported = false;
        self.opening = None;
        self.service.update(cx, |service, cx| match command {
            Analysis::Scan => service.scan_review(cx),
            Analysis::Refresh => service.refresh_review(cx),
            Analysis::Cancel => service.cancel_review(cx),
        });
        cx.notify();
    }

    fn choose_report(&mut self, cx: &mut Context<Self>) {
        if self.service.read(cx).blocked(cx).is_some() || self.file_task.is_some() {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(ui::t("Import a local XML or JSON report from this workspace").into()),
        });
        self.file_task = Some(cx.spawn(async move |view, cx| {
            let result = picker.await;
            view.update(cx, |this, cx| {
                this.file_task = None;
                cx.notify();
                if this.service.read(cx).blocked(cx).is_some() {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) if paths.len() == 1 => {
                        if let Some(path) = paths.into_iter().next() {
                            this.import(path, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => this.error = Some(ui::t("Could not select a local report.").into()),
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn import(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.service.read(cx).blocked(cx).is_some() {
            return;
        }
        self.exported = false;
        self.opening = None;
        self.error = self
            .service
            .update(cx, |service, cx| service.import_review(path, cx))
            .err()
            .map(|error| error.to_string());
        cx.notify();
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.current(cx).map(Arc::downgrade) else {
            return;
        };
        if self.file_task.is_some() {
            return;
        }
        self.exported = false;
        self.error = None;
        let picker = cx.prompt_for_new_path(paths::home_dir(), Some("java-quality-summary.json"));
        self.file_task = Some(cx.spawn(async move |view, cx| {
            let result = picker.await;
            let task = view
                .update(cx, |this, cx| {
                    let path = match result {
                        Ok(Ok(Some(path))) => path,
                        Ok(Ok(None)) => return None,
                        _ => {
                            this.error = Some(ui::t("Could not select a destination.").into());
                            return None;
                        }
                    };
                    // A save dialog can outlive both its report and the workspace's trust grant.
                    let Some(report) = this
                        .current(cx)
                        .filter(|report| snapshot.ptr_eq(&Arc::downgrade(report)))
                    else {
                        this.error =
                            Some(ui::t("The report changed. Review it before exporting.").into());
                        return None;
                    };
                    Some(this.service.update(cx, |service, cx| {
                        service.export_review(report.clone(), path, cx)
                    }))
                })
                .log_err()
                .flatten();
            let result = if let Some(task) = task {
                Some(task.await)
            } else {
                None
            };
            view.update(cx, |this, cx| {
                this.file_task = None;
                match result {
                    Some(Ok(())) => this.exported = true,
                    Some(Err(error)) => this.error = Some(error.to_string()),
                    None => {}
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn set_rule(&mut self, key: String, enabled: bool, cx: &mut Context<Self>) {
        if !configurable(&key) || self.service.read(cx).blocked(cx).is_some() {
            return;
        }
        self.error = None;
        self.exported = false;
        self.service
            .update(cx, |service, cx| service.set_review_rule(key, enabled, cx));
        cx.notify();
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.current(cx).cloned() else {
            return;
        };
        let Some(&row) = self.rows.get(self.selected) else {
            return;
        };
        if !report.findings.get(row.finding).is_some_and(can_open) {
            self.select(self.selected, true, cx);
            return;
        }
        self.error = None;
        let request = self.service.update(cx, |service, cx| {
            service.open_review(report.clone(), row.finding, cx)
        });
        self.opening = Some(cx.spawn_in(window, async move |view, cx| {
            let result = request.await;
            cx.update(|window, cx| {
                let target = view
                    .update(cx, |this, cx| {
                        this.opening = None;
                        cx.notify();
                        if !this
                            .current(cx)
                            .is_some_and(|current| Arc::ptr_eq(current, &report))
                        {
                            return None;
                        }
                        match result {
                            Ok(location) => {
                                Some((this.service.read(cx).workspace.upgrade()?, location))
                            }
                            Err(error) => {
                                this.error = Some(error.to_string());
                                None
                            }
                        }
                    })
                    .log_err()
                    .flatten();
                // Activating the editor synchronously deactivates this workbench item.
                if let Some((workspace, location)) = target {
                    let range = location.range.to_point(location.buffer.read(cx));
                    let editor = workspace.update(cx, |workspace, cx| {
                        workspace.open_project_item::<Editor>(
                            None,
                            location.buffer,
                            true,
                            true,
                            true,
                            true,
                            window,
                            cx,
                        )
                    });
                    editor.update(cx, |editor, cx| {
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::center()).unfold(),
                            window,
                            cx,
                            |selections| selections.select_ranges([range]),
                        );
                    });
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() || self.service.read(cx).blocked(cx).is_some() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let root = self.focus.is_focused(window);
        let search = self.search.focus_handle(cx).contains_focused(window, cx);
        if key == "escape" {
            if !root {
                self.focus.focus(window, cx);
            } else if self.compact && self.details {
                self.back(window, cx);
            } else if !self.query.is_empty() || self.filters != Filters::default() {
                self.clear_filters(window, cx);
            } else if self.service.read(cx).review_running() {
                self.analyze(Analysis::Cancel, cx);
            } else {
                return;
            }
        } else if root || search {
            match key {
                "/" if root
                    && self
                        .current(cx)
                        .is_some_and(|report| !report.findings.is_empty()) =>
                {
                    self.details = false;
                    self.search.focus_handle(cx).focus(window, cx);
                    cx.notify();
                }
                "left" if root && self.compact && self.details => self.back(window, cx),
                "right" | "space" if root => self.select(self.selected, true, cx),
                "enter" if !self.rows.is_empty() => {
                    self.focus.focus(window, cx);
                    self.open(window, cx);
                }
                "up" | "down" | "home" | "end" if !self.rows.is_empty() => {
                    let last = self.rows.len().saturating_sub(1);
                    let position = match key {
                        "up" => self.selected.saturating_sub(1),
                        "down" => self.selected.saturating_add(1).min(last),
                        "home" if root => 0,
                        "end" if root => last,
                        _ => return,
                    };
                    self.select(position, self.details, cx);
                }
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }
}

fn can_open(finding: &Finding) -> bool {
    finding.site.is_some()
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small)
}

fn muted(text: impl Into<SharedString>) -> Label {
    small(text).color(Color::Muted)
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
        .tab_index(0_isize)
}

fn button(id: &'static str, icon: IconName, label: impl Into<SharedString>) -> Button {
    Button::new(id, label)
        .start_icon(Icon::new(icon).size(IconSize::Small))
        .label_size(LabelSize::Small)
        .tab_index(0_isize)
}

fn empty(icon: IconName, message: &'static str) -> Div {
    v_flex()
        .w_full()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .items_center()
        .justify_center()
        .gap_2()
        .p_3()
        .child(
            Icon::new(icon)
                .size(IconSize::Custom(rems(1.6)))
                .color(Color::Muted),
        )
        .child(muted(message).text_center())
}

fn choices<T: Copy + Eq + 'static>(
    owner: gpui::WeakEntity<Review>,
    selected: Option<T>,
    values: &'static [T],
    label: fn(T) -> &'static str,
    set: fn(&mut Filters, Option<T>),
) -> impl Fn(ContextMenu, &mut Window, &mut Context<ContextMenu>) -> ContextMenu {
    move |mut menu, _, _| {
        for value in std::iter::once(None).chain(values.iter().copied().map(Some)) {
            let owner = owner.clone();
            menu = menu.toggleable_entry(
                value.map_or(ui::t("All"), label),
                selected == value,
                IconPosition::End,
                None,
                move |_, cx| {
                    owner
                        .update(cx, |this, cx| {
                            set(&mut this.filters, value);
                            this.filter(None, cx);
                        })
                        .log_err();
                },
            );
        }
        menu
    }
}

impl Review {
    fn filter_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let filters = self.filters;
        let labels = filters.labels();
        let owner = cx.weak_entity();
        let count = labels.len();
        let title = if count == 0 {
            ui::t("Filter").to_owned()
        } else {
            format!("{} · {count}", ui::t("Filter"))
        };
        let tooltip = if count == 0 {
            title.clone()
        } else {
            labels.join(" · ")
        };
        PopoverMenu::new("quality-filters")
            .trigger_with_tooltip(
                button("quality-filter", IconName::Filter, title)
                    .when(count > 0, |button| button.color(Color::Accent))
                    .aria_label(tooltip.clone()),
                Tooltip::text(tooltip),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    let uncertain = owner.clone();
                    let reset = owner.clone();
                    menu.submenu(
                        ui::t("Source"),
                        choices(
                            owner.clone(),
                            filters.source,
                            &[
                                Tool::Local,
                                Tool::Jdt,
                                Tool::Sonar,
                                Tool::SpotBugs,
                                Tool::Pmd,
                                Tool::Checkstyle,
                                Tool::DependencyCheck,
                            ],
                            |tool| tool.label(),
                            |filters, value| filters.source = value,
                        ),
                    )
                    .submenu(
                        ui::t("Severity"),
                        choices(
                            owner.clone(),
                            filters.severity,
                            &[
                                Level::Blocker,
                                Level::Critical,
                                Level::Major,
                                Level::Minor,
                                Level::Info,
                            ],
                            |level| severity(level).0,
                            |filters, value| filters.severity = value,
                        ),
                    )
                    .submenu(
                        ui::t("Category"),
                        choices(
                            owner.clone(),
                            filters.category,
                            &[
                                Category::Correctness,
                                Category::Style,
                                Category::Security,
                                Category::Dependency,
                                Category::Resource,
                                Category::Concurrency,
                                Category::Privacy,
                                Category::Configuration,
                            ],
                            category,
                            |filters, value| filters.category = value,
                        ),
                    )
                    .separator()
                    .toggleable_entry(
                        ui::t("Unverified location"),
                        filters.uncertain,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            uncertain
                                .update(cx, |this, cx| {
                                    this.filters.uncertain = !filters.uncertain;
                                    this.filter(None, cx);
                                })
                                .log_err();
                        },
                    )
                    .entry(
                        ui::t("Clear Search and Filters"),
                        None,
                        move |window, cx| {
                            reset
                                .update(cx, |this, cx| this.clear_filters(window, cx))
                                .log_err();
                        },
                    )
                }))
            })
    }

    fn toolbar(&self, report: Option<&QualityReport>, cx: &Context<Self>) -> Div {
        let running = self.service.read(cx).review_running();
        let busy = running || self.file_task.is_some();
        let unavailable = busy
            || report.is_none_or(|report| {
                report.reports == 0 && report.files == 0 && report.findings.is_empty()
            });
        let mut bar = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant);
        if running {
            bar = bar.child(
                button("quality-cancel", IconName::Stop, ui::t("Cancel"))
                    .color(Color::Error)
                    .on_click(cx.listener(|this, _, _, cx| this.analyze(Analysis::Cancel, cx))),
            );
        } else {
            bar = bar.child(
                button("quality-scan", IconName::PlayFilled, ui::t("Scan"))
                    .color(Color::Accent)
                    .disabled(busy)
                    .tooltip(Tooltip::text(ui::t("Scan Java files in this workspace")))
                    .on_click(cx.listener(|this, _, _, cx| this.analyze(Analysis::Scan, cx))),
            );
        }
        bar = bar.child(
            icon_button(
                "quality-refresh",
                IconName::RefreshTitle,
                ui::t("Refresh imported reports and live findings"),
            )
            .disabled(busy)
            .on_click(cx.listener(|this, _, _, cx| this.analyze(Analysis::Refresh, cx))),
        );
        let import = ui::t("Import report…");
        let export = ui::t("Export redacted summary…");
        let inspect = ui::t("Java Inspections");
        let inspections = |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
            window.dispatch_action(Box::new(OpenInspections), cx);
        };
        if self.compact {
            bar = bar
                .child(
                    icon_button("quality-import", IconName::FolderOpen, import)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.choose_report(cx))),
                )
                .child(
                    icon_button("quality-export", IconName::Download, export)
                        .disabled(unavailable)
                        .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                )
                .child(div().flex_1())
                .child(
                    icon_button("quality-inspections", IconName::CircleAlert, inspect)
                        .on_click(inspections),
                );
        } else {
            bar = bar
                .child(
                    button("quality-import", IconName::FolderOpen, import)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.choose_report(cx))),
                )
                .child(
                    button("quality-export", IconName::Download, export)
                        .disabled(unavailable)
                        .tooltip(Tooltip::text(ui::t(
                            "Save all findings to a new JSON file, including filtered results.",
                        )))
                        .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                )
                .child(div().flex_1())
                .child(
                    button("quality-inspections", IconName::CircleAlert, inspect)
                        .on_click(inspections),
                );
        }
        let disabled = panel::disabled_rules(cx)
            .filter(|key| configurable(key))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !disabled.is_empty() {
            let owner = cx.weak_entity();
            let title = ui::t("Enable Rule for User");
            bar = bar.child(
                PopoverMenu::new("quality-restore-rules")
                    .trigger_with_tooltip(
                        IconButton::new("quality-restore", IconName::Settings)
                            .aria_label(title)
                            .icon_size(IconSize::Small)
                            .tab_index(0_isize),
                        Tooltip::text(title),
                    )
                    .menu(move |window, cx| {
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            menu = menu.header(title);
                            for key in &disabled {
                                let key = key.clone();
                                let owner = owner.clone();
                                menu = menu.entry(key.clone(), None, move |_, cx| {
                                    owner
                                        .update(cx, |this, cx| this.set_rule(key.clone(), true, cx))
                                        .log_err();
                                });
                            }
                            menu
                        }))
                    }),
            );
        }
        bar
    }

    fn search_bar(&self, window: &Window, cx: &Context<Self>) -> Div {
        let focus = self.search.focus_handle(cx).tab_index(0).tab_stop(true);
        let focused = focus.contains_focused(window, cx);
        let colors = cx.theme().colors();
        h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .p_2()
            .child(
                h_flex()
                    .track_focus(&focus)
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .gap_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if focused {
                        colors.border_focused
                    } else {
                        colors.border
                    })
                    .bg(colors.editor_background)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1().min_w_0().child(self.search.clone()))
                    .when(!self.query.is_empty(), |bar| {
                        bar.child(
                            icon_button("quality-clear", IconName::Close, ui::t("Clear search"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search
                                        .update(cx, |editor, cx| editor.clear(window, cx));
                                    this.search.focus_handle(cx).focus(window, cx);
                                })),
                        )
                    }),
            )
            .child(self.filter_menu(cx))
    }
}

impl Review {
    fn row(
        &self,
        report: &Arc<QualityReport>,
        position: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<ListItem> {
        let row = *self.rows.get(position)?;
        let finding = report.findings.get(row.finding)?;
        let preview = finding.evidence.get(row.evidence)?;
        let (level, icon, color) = severity(finding.level);
        let title = if preview.message.is_empty() {
            preview.rule.clone()
        } else if let Some(advisory) = preview.rule.strip_prefix("dependency-check:") {
            format!("{advisory} · {}", preview.message)
        } else {
            preview.message.clone()
        };
        let sources = finding.evidence.len();
        let detail = if let Some(dependency) = &finding.dependency {
            dependency.clone()
        } else if let Some(site) = &finding.site {
            location(site, &self.roots)
        } else {
            ui::t("Unverified location").to_owned()
        };
        let tools = source_names(finding);
        let tooltip = format!("{level} · {tools} · {}\n{title}\n{detail}", preview.rule);
        let snapshot = Arc::downgrade(report);
        let selected = self.selected == position;
        Some(
            ListItem::new(("quality-finding", row.finding))
                .height(rems(3.25))
                .inset(true)
                .rounded()
                .aria_role(gpui::Role::Button)
                .aria_label(tooltip.clone())
                .tooltip(Tooltip::text(tooltip))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |item| {
                    item.aria_active_descendant()
                })
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .child(small(title).truncate())
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .child(
                                    Label::new(tools)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent)
                                        .truncate(),
                                )
                                .child(
                                    Label::new(detail)
                                        .size(LabelSize::XSmall)
                                        .color(if can_open(finding) {
                                            Color::Muted
                                        } else {
                                            Color::Warning
                                        })
                                        .truncate_start()
                                        .flex_1(),
                                ),
                        ),
                )
                .when(sources > 1, |item| {
                    item.end_slot(
                        Label::new(format!("×{sources}"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                })
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if this
                            .rows
                            .get(position)
                            .is_some_and(|current| current.finding == row.finding)
                            && this
                                .current(cx)
                                .is_some_and(|report| snapshot.ptr_eq(&Arc::downgrade(report)))
                        {
                            this.focus.focus(window, cx);
                            this.select(position, true, cx);
                            if event.click_count() >= 2 {
                                this.open(window, cx);
                            }
                        }
                    }),
                ),
        )
    }

    fn listing(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut listing = v_flex()
            .h_full()
            .min_h_0()
            .min_w_0()
            .when(self.compact || self.rows.is_empty(), |list| list.flex_1())
            .when(!self.compact && !self.rows.is_empty(), |list| {
                list.w(gpui::relative(0.43))
                    .border_r_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(self.search_bar(window, cx));
        if self.filters != Filters::default() {
            let filter = self.filters.labels().join(" · ");
            listing = listing.child(
                h_flex()
                    .id("quality-active-filters")
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .pb_1()
                    .gap_1()
                    .tooltip(Tooltip::text(filter.clone()))
                    .child(muted(filter).truncate().flex_1())
                    .child(
                        icon_button("quality-reset", IconName::Close, ui::t("Clear Filter"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.filters = Filters::default();
                                this.filter(None, cx);
                            })),
                    ),
            );
        }
        if self.searching.is_some() {
            return listing.child(empty(IconName::MagnifyingGlass, ui::t("Searching…")));
        }
        if self.rows.is_empty() {
            return listing.child(empty(
                IconName::MagnifyingGlass,
                ui::t("No matching issues"),
            ));
        }
        let list = uniform_list(
            "quality-findings",
            self.rows.len(),
            cx.processor(|this, range: Range<usize>, window, cx| {
                // Validating a snapshot also walks the project's build models.
                let Some(report) = this.current(cx) else {
                    return Vec::new();
                };
                range
                    .filter_map(|position| this.row(report, position, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full();
        listing.child(
            div()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .px_1()
                .pb_1()
                .child(list)
                .vertical_scrollbar_for(&self.list_scroll, window, cx),
        )
    }

    fn evidence(
        &self,
        item: &Evidence,
        index: usize,
        report: &Arc<QualityReport>,
        cx: &Context<Self>,
    ) -> Div {
        let version = item
            .version
            .as_deref()
            .unwrap_or(ui::t("Version not reported"));
        let (level, _, color) = severity(item.level);
        let mut block = v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1p5()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1p5()
                    .child(small(item.tool.label()).weight(FontWeight::SEMIBOLD))
                    .child(muted(version.to_owned()))
                    .child(div().flex_1())
                    .child(small(level).color(color))
                    .child(muted(format!(
                        "{} · {}",
                        ui::t("Original level"),
                        item.original_level
                    ))),
            )
            .child(
                small(item.rule.clone())
                    .buffer_font(cx)
                    .color(Color::Accent),
            )
            .child(Label::new(item.message.clone()))
            .when(!item.detail.is_empty(), |block| {
                block.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .gap_x_3()
                        .gap_y_0p5()
                        .children(item.detail.iter().map(|text| muted(text.clone()))),
                )
            })
            .when_some(item.suggestion.as_ref(), |block, suggestion| {
                block.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_0p5()
                        .child(small(ui::t("Suggestion")).weight(FontWeight::MEDIUM))
                        .child(small(suggestion.clone())),
                )
            })
            .child(muted(format!("{} · {}", ui::t("Scope"), item.scope)));
        if let Some(path) = &item.report {
            block = block.child(muted(format!(
                "{} · {}",
                ui::t("Report"),
                relative_path(path, &self.roots).display()
            )));
        }
        if item.tool != Tool::Jdt && configurable(&item.rule) {
            let rule = item.rule.clone();
            let enable = panel::disabled_rules(cx).any(|key| key == rule);
            let snapshot = Arc::downgrade(report);
            let title = if enable {
                ui::t("Enable Rule for User")
            } else {
                ui::t("Disable Rule for User")
            };
            block = block.child(
                h_flex().child(
                    Button::new(("quality-toggle-rule", index), title)
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .aria_label(format!("{title} · {rule}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .current(cx)
                                .is_some_and(|current| snapshot.ptr_eq(&Arc::downgrade(current)))
                            {
                                this.set_rule(rule.clone(), enable, cx);
                            }
                        })),
                ),
            );
        }
        block
    }

    fn detail(
        &self,
        report: &Arc<QualityReport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let row = *self.rows.get(self.selected)?;
        let finding = report.findings.get(row.finding)?;
        let (label, icon, color) = severity(finding.level);
        let count = finding.evidence.len();
        let mut pane = v_flex()
            .h_full()
            .min_w_0()
            .min_h_0()
            .flex_1()
            .overflow_hidden();
        if self.compact {
            pane = pane.child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        button(
                            "quality-back",
                            IconName::ChevronLeft,
                            ui::t("Back to Issues"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.back(window, cx))),
                    ),
            );
        }
        let mut header = v_flex().w_full().min_w_0().flex_none().gap_1p5().child(
            h_flex()
                .min_w_0()
                .flex_wrap()
                .gap_1p5()
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(small(label).color(color))
                .child(Label::new(category(finding.category)).weight(FontWeight::MEDIUM))
                .child(div().flex_1())
                .child(muted(format!("{} · {count}", ui::t("Evidence")))),
        );
        if count > 1 {
            header = header.child(small(source_names(finding)).color(Color::Accent));
        }
        if !finding.module.is_empty() || finding.uncertain || finding.site.is_none() {
            header = header.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_2()
                    .when(!finding.module.is_empty(), |row| {
                        row.child(muted(format!("{} · {}", ui::t("Module"), finding.module)))
                    })
                    .when(finding.uncertain, |row| {
                        row.child(small(ui::t("Static candidate")).color(Color::Warning))
                    })
                    .when(finding.site.is_none(), |row| {
                        row.child(small(ui::t("Unverified location")).color(Color::Warning))
                    }),
            );
        }
        if let Some(dependency) = &finding.dependency {
            header = header.child(small(dependency.clone()).buffer_font(cx));
        }
        if let Some(site) = &finding.site {
            let text = location(site, &self.roots);
            let snapshot = Arc::downgrade(report);
            header = header.child(
                h_flex().min_w_0().child(
                    Button::new("quality-open", text.clone())
                        .start_icon(Icon::new(IconName::FileCode).size(IconSize::Small))
                        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                        .label_size(LabelSize::Small)
                        .color(Color::Accent)
                        .truncate(true)
                        .tab_index(0_isize)
                        .aria_label(format!("{} · {text}", ui::t("Go to source")))
                        .tooltip(Tooltip::text(text))
                        .disabled(self.opening.is_some())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this
                                .rows
                                .get(this.selected)
                                .is_some_and(|selected| selected.finding == row.finding)
                                && this.current(cx).is_some_and(|current| {
                                    snapshot.ptr_eq(&Arc::downgrade(current))
                                })
                            {
                                this.open(window, cx);
                            }
                        })),
                ),
            );
        }
        const PAGE_SIZE: usize = 4;
        let offset = self.evidence_offset;
        if count > PAGE_SIZE {
            let end = (offset + PAGE_SIZE).min(count);
            let mut pager = h_flex()
                .gap_1()
                .child(muted(format!("{}–{end} / {count}", offset + 1)));
            for (id, icon, label, next) in [
                (
                    "quality-previous",
                    IconName::ChevronLeft,
                    ui::t("Previous page"),
                    offset.checked_sub(PAGE_SIZE),
                ),
                (
                    "quality-next",
                    IconName::ChevronRight,
                    ui::t("Next page"),
                    (end < count).then_some(end),
                ),
            ] {
                let snapshot = Arc::downgrade(report);
                pager = pager.child(
                    icon_button(id, icon, label)
                        .disabled(next.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(next) = next
                                && this
                                    .rows
                                    .get(this.selected)
                                    .is_some_and(|current| current.finding == row.finding)
                                && this
                                    .current(cx)
                                    .is_some_and(|report| snapshot.ptr_eq(&Arc::downgrade(report)))
                            {
                                this.evidence_offset = next;
                                this.detail_scroll.set_offset(Default::default());
                                cx.notify();
                            }
                        })),
                );
            }
            header = header.child(pager);
        }
        let mut content = v_flex()
            .id("quality-detail")
            .min_w_0()
            .min_h_0()
            .w_full()
            .flex_1()
            .overflow_y_scroll()
            .track_scroll(&self.detail_scroll)
            .p_3()
            .gap_3()
            .child(header);
        // A file can carry thousands of observations for one rule. Start with the
        // matching analyzer, then page through the remaining evidence once.
        for (index, item) in finding
            .evidence
            .iter()
            .enumerate()
            .cycle()
            .skip(row.evidence)
            .take(count)
            .skip(offset)
            .take(PAGE_SIZE)
        {
            content = content.child(self.evidence(item, index, report, cx));
        }
        Some(pane.child(content.vertical_scrollbar_for(&self.detail_scroll, window, cx)))
    }
}

impl Review {
    fn footer(&self, report: Option<&QualityReport>, cx: &Context<Self>) -> impl IntoElement {
        let service = self.service.read(cx);
        let status = if self.exported {
            ui::t("Redacted summary saved.")
        } else if self.opening.is_some() {
            ui::t("Opening source…")
        } else if self.file_task.is_some() {
            ui::t("Waiting for file selection…")
        } else {
            service.review_status()
        };
        let mut text = status.to_owned();
        if let Some(report) = report {
            let counts = format!(
                "{} {}   {} {}   {} {}",
                ui::t("Files"),
                report.files,
                ui::t("Reports"),
                report.reports,
                ui::t("Reused"),
                report.reused,
            );
            if !text.is_empty() {
                text.push_str("   ·   ");
            }
            text.push_str(&counts);
        }
        h_flex()
            .id("quality-status")
            .flex_none()
            .min_w_0()
            .w_full()
            .gap_2()
            .px_3()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .tooltip(Tooltip::text(text.clone()))
            .child(muted(text).truncate().flex_1())
            .when_some(report, |bar, report| {
                bar.child(muted(format!(
                    "{} / {}",
                    self.rows.len(),
                    report.findings.len()
                )))
            })
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let service = self.service.read(cx);
        if let Some(reason) = service.blocked(cx) {
            return empty(IconName::Lock, reason);
        }
        let report = self.current(cx);
        let mut root = v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(self.toolbar(report.map(Arc::as_ref), cx));
        let mut notices = Vec::new();
        if let Some(error) = &self.error {
            notices.push(error.clone());
        }
        if let Some(report) = report {
            if report.omitted > 0 {
                notices
                    .push(ui::t("{} entries omitted").replace("{}", &report.omitted.to_string()));
            }
            notices.extend(report.notices.iter().cloned());
        }
        if !notices.is_empty() {
            let text = notices.join(" · ");
            root = root.child(
                h_flex()
                    .id("quality-notices")
                    .min_w_0()
                    .w_full()
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .tooltip(Tooltip::text(text.clone()))
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .child(small(text).color(Color::Warning).flex_1().line_clamp(2))
                    .when(self.error.is_some(), |row| {
                        row.child(
                            icon_button("quality-dismiss", IconName::Close, ui::t("Close"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.error = None;
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        if let Some(report) = report.filter(|report| !report.findings.is_empty()) {
            let with_detail = !self.rows.is_empty() && (!self.compact || self.details);
            let mut body = h_flex().flex_1().min_w_0().min_h_0().w_full();
            if !with_detail || !self.compact {
                body = body.child(self.listing(window, cx));
            }
            if with_detail {
                body = body.children(self.detail(report, window, cx));
            }
            root = root.child(body);
        } else if service.review_running() {
            root = root.child(empty(IconName::Clock, ui::t("Analyzing…")));
        } else if report.is_some_and(|report| report.files > 0 || report.reports > 0) {
            root = root.child(empty(
                IconName::ListTodo,
                ui::t("No findings in the available results."),
            ));
        } else {
            root = root.child(empty(
                IconName::ListTodo,
                ui::t("Scan Java files or import a local report."),
            ));
        }
        root.child(self.footer(report.map(Arc::as_ref), cx))
    }
}

impl Render for Review {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus)
            .tab_group()
            .key_context("JavaQuality")
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(49.).to_pixels(window.rem_size());
                        if narrow != compact {
                            owner.update(cx, |this, cx| {
                                this.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            )
            .child(self.body(window, cx))
    }
}

impl Focusable for Review {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for Review {}

impl Item for Review {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.opening = None;
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Java Quality & Security").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::CircleAlert))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub enum Drive {
    Scan,
    Refresh,
    Cancel,
    Import(PathBuf),
    Search(String),
    Source(Option<Tool>),
    Severity(Option<Level>),
    Category(Option<Category>),
    Select(usize),
    Open,
    Back,
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub report: Option<Arc<QualityReport>>,
    pub visible: Vec<usize>,
    pub selected: Option<usize>,
    pub compact: bool,
    pub details: bool,
    pub error: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<Review>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<Review>(cx)
        .context("Java Quality & Security is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let view = item(workspace, cx)?;
    let view = view.read(cx);
    let service = view.service.read(cx);
    if service.review_running()
        || view.file_task.is_some()
        || view.opening.is_some()
        || view.searching.is_some()
    {
        return Ok(None);
    }
    let report = view.current(cx).cloned();
    let visible = if report.is_some() {
        view.rows.iter().map(|row| row.finding).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    Ok(Some(Snapshot {
        selected: visible.get(view.selected).copied(),
        compact: view.compact,
        details: !visible.is_empty() && (!view.compact || view.details),
        error: service
            .blocked(cx)
            .map(str::to_owned)
            .or_else(|| view.error.clone()),
        visible,
        report,
    }))
}

#[cfg(any(test, feature = "test-support"))]
pub fn drive(
    workspace: &Workspace,
    command: Drive,
    window: &mut Window,
    cx: &mut App,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    item(workspace, cx)?.update(cx, |this, cx| {
        this.focus.focus(window, cx);
        match command {
            Drive::Scan => this.analyze(Analysis::Scan, cx),
            Drive::Refresh => this.analyze(Analysis::Refresh, cx),
            Drive::Cancel => this.analyze(Analysis::Cancel, cx),
            Drive::Import(path) => this.import(path, cx),
            Drive::Search(text) => this
                .search
                .update(cx, |search, cx| search.set_text(text, window, cx)),
            Drive::Select(id) => {
                let position = this
                    .rows
                    .iter()
                    .position(|row| row.finding == id)
                    .context("Finding is not visible")?;
                this.select(position, true, cx);
            }
            Drive::Open => this.open(window, cx),
            Drive::Back => this.back(window, cx),
            Drive::Source(value) => {
                this.filters.source = value;
                this.filter(None, cx);
            }
            Drive::Severity(value) => {
                this.filters.severity = value;
                this.filter(None, cx);
            }
            Drive::Category(value) => {
                this.filters.category = value;
                this.filter(None, cx);
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_quality::{inspection_actions::tests::setup, review_store::set_fixture};
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::{TestAppContext, size};
    use settings::SettingsStore;

    fn report(path: PathBuf) -> QualityReport {
        let local = Evidence::live(
            Tool::Local,
            "local:unsafe-call",
            "MAJOR",
            "Check this call",
            "workspace",
            Some("1".into()),
        );
        let mut pmd = Evidence::live(
            Tool::Pmd,
            "pmd:UnsafeCall",
            "1",
            "Additional finding",
            "module",
            Some("7.10".into()),
        );
        pmd.report = Some(path.with_file_name("pmd.xml"));
        pmd.detail.push("Data flow evidence".into());
        let mut dependency = Evidence::live(
            Tool::DependencyCheck,
            "dependency-check:CVE-0000-0000",
            "HIGH",
            "Dependency requires review",
            "build",
            None,
        );
        dependency.report = Some(path.with_file_name("dependency.json"));
        QualityReport {
            findings: vec![
                Finding {
                    level: Level::Critical,
                    category: Category::Security,
                    module: "server".into(),
                    site: Some(Site {
                        path,
                        range: [1, 6, 1, 7],
                    }),
                    dependency: None,
                    evidence: vec![local, pmd],
                    uncertain: false,
                },
                Finding {
                    level: Level::Critical,
                    category: Category::Dependency,
                    module: "client".into(),
                    site: None,
                    dependency: Some("org.example:component:1.2".into()),
                    evidence: vec![dependency],
                    uncertain: true,
                },
            ],
            files: 1,
            reports: 2,
            ..Default::default()
        }
    }

    fn fixture(
        cx: &mut EditorLspTestContext,
        service: &Entity<QualityService>,
        report: QualityReport,
    ) {
        cx.update(|_, cx| {
            service.update(cx, |service, cx| set_fixture(service, report, cx));
        });
        cx.run_until_parked();
    }

    fn state(cx: &mut EditorLspTestContext) -> Snapshot {
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.items_of_type::<Review>(cx).count(), 1);
            ready(workspace, cx)
                .expect("quality item")
                .expect("idle item")
        })
    }

    fn run(cx: &mut EditorLspTestContext, command: Drive) -> Snapshot {
        cx.update_workspace(|workspace, window, cx| {
            drive(workspace, command, window, cx).expect("drive")
        });
        state(cx)
    }

    #[test]
    fn grouped_evidence_filters_never_cross_analyzers_or_match_parent_directories() {
        let report = report(EditorLspTestContext::root_path().join("Main.java"));
        let filters = Filters {
            source: Some(Tool::Pmd),
            ..Default::default()
        };
        let rows = filters.matches(&report, "main.java 7.10 pmd.xml flow", &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.first().map(|row| row.evidence), Some(1));
        assert!(filters.matches(&report, "check this call", &[]).is_empty());
        assert!(filters.matches(&report, "root", &[]).is_empty());
        let mismatched = Filters {
            severity: Some(Level::Major),
            ..filters
        };
        assert!(mismatched.matches(&report, "", &[]).is_empty());
        let unavailable = Filters {
            uncertain: true,
            ..Default::default()
        };
        let rows = unavailable.matches(&report, "client component:1.2", &[]);
        assert_eq!(rows.first().map(|row| row.finding), Some(1));
        assert!(!configurable("jdtls:123"));
        assert!(configurable("dependency-check:CVE-0000-0000"));
    }

    #[gpui::test]
    async fn workbench_is_read_only_on_open_and_tracks_group_selection(cx: &mut TestAppContext) {
        let (mut cx, service) = setup(cx).await;
        cx.dispatch_action(ShowJavaQuality);
        cx.dispatch_action(ShowJavaQuality);
        let initial = state(&mut cx);
        assert!(
            initial
                .report
                .as_ref()
                .is_none_or(|report| report.files == 0 && report.reports == 0)
        );
        assert!(!cx.did_prompt_for_paths() && !cx.did_prompt_for_new_path());
        let mut report = report(cx.buffer_lsp_url.to_file_path().expect("local Java file"));
        fixture(&mut cx, &service, report.clone());
        cx.simulate_resize(size(px(380.), px(640.)));
        assert!(state(&mut cx).compact);
        cx.simulate_keystrokes("end space");
        let selected = state(&mut cx);
        assert_eq!(selected.selected, Some(1));
        assert!(selected.details);
        cx.simulate_keystrokes("enter");
        cx.update_workspace(|workspace, _, cx| {
            assert!(workspace.active_item_as::<Review>(cx).is_some());
        });
        report.findings.reverse();
        fixture(&mut cx, &service, report);
        assert_eq!(state(&mut cx).selected, Some(0));
        cx.simulate_keystrokes("escape");
        assert!(!state(&mut cx).details);
        cx.simulate_resize(size(px(1310.), px(800.)));
        let wide = state(&mut cx);
        assert!(!wide.compact && wide.details);
    }

    #[gpui::test]
    async fn keyboard_and_filters_keep_the_matching_evidence_and_clear_revoked_data(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        cx.dispatch_action(ShowJavaQuality);
        let report = report(cx.buffer_lsp_url.to_file_path().expect("local Java file"));
        fixture(&mut cx, &service, report);
        cx.simulate_keystrokes("/");
        cx.simulate_input("PMD.XML");
        assert_eq!(state(&mut cx).visible, [0]);
        cx.update_workspace(|workspace, _, cx| {
            let view = item(workspace, cx).expect("quality item");
            assert_eq!(view.read(cx).rows.first().map(|row| row.evidence), Some(1));
        });
        cx.simulate_keystrokes("escape escape");
        assert_eq!(state(&mut cx).visible, [0, 1]);
        assert_eq!(run(&mut cx, Drive::Source(Some(Tool::Local))).visible, [0]);
        assert!(
            run(&mut cx, Drive::Severity(Some(Level::Critical)))
                .visible
                .is_empty()
        );
        assert_eq!(run(&mut cx, Drive::Source(None)).visible, [0, 1]);
        assert_eq!(
            run(&mut cx, Drive::Category(Some(Category::Dependency))).visible,
            [1]
        );
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|settings, cx| {
                settings
                    .set_user_settings(r#"{"code_quality":{"enabled":false}}"#, cx)
                    .result()
            })
            .expect("disable quality checks");
        });
        let blocked = state(&mut cx);
        assert!(blocked.visible.is_empty() && blocked.report.is_none() && blocked.error.is_some());
        cx.update_workspace(|workspace, _, cx| {
            let view = item(workspace, cx).expect("quality item");
            let view = view.read(cx);
            assert!(view.rows.is_empty() && view.report.is_none() && view.roots.is_empty());
            assert!(view.query.is_empty() && view.search.read(cx).is_empty(cx));
            assert!(view.filters == Filters::default());
        });
    }

    #[gpui::test]
    async fn native_file_prompts_preserve_results_and_reject_superseded_exports(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        cx.dispatch_action(ShowJavaQuality);
        let report = report(cx.buffer_lsp_url.to_file_path().expect("local Java file"));
        fixture(&mut cx, &service, report.clone());
        let view =
            cx.update_workspace(|workspace, _, cx| item(workspace, cx).expect("quality item"));
        cx.update(|_, cx| view.update(cx, |this, cx| this.choose_report(cx)));
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            None
        });
        let after = state(&mut cx);
        assert_eq!(after.visible, [0, 1]);
        assert!(after.error.is_none());
        cx.update(|_, cx| view.update(cx, |this, cx| this.export(cx)));
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| None);
        assert!(state(&mut cx).error.is_none());
        cx.update(|_, cx| view.update(cx, |this, cx| this.export(cx)));
        fixture(&mut cx, &service, report);
        let temp = tempfile::tempdir().expect("test directory");
        let destination = temp.path().join("summary.json");
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        assert_eq!(
            state(&mut cx).error.as_deref(),
            Some(ui::t("The report changed. Review it before exporting."))
        );
        assert!(!destination.exists());
    }

    #[gpui::test]
    async fn confirmed_export_includes_filtered_groups_without_diagnostic_text(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        cx.dispatch_action(ShowJavaQuality);
        let report = report(cx.buffer_lsp_url.to_file_path().expect("local Java file"));
        fixture(&mut cx, &service, report);
        assert_eq!(run(&mut cx, Drive::Source(Some(Tool::Pmd))).visible, [0]);
        let view =
            cx.update_workspace(|workspace, _, cx| item(workspace, cx).expect("quality item"));
        let temp = tempfile::tempdir().expect("test directory");
        let destination = temp
            .path()
            .canonicalize()
            .expect("local directory")
            .join("summary.json");
        cx.update(|_, cx| view.update(cx, |this, cx| this.export(cx)));
        assert!(cx.did_prompt_for_new_path() && !destination.exists());
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        assert_eq!(state(&mut cx).error, None);
        let text = std::fs::read_to_string(&destination).expect("summary");
        assert!(!text.contains("Additional finding") && !text.contains("Data flow evidence"));
        let summary: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(
            summary
                .get("findings")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(2)
        );
        cx.update(|_, cx| view.update(cx, |this, cx| this.export(cx)));
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        assert!(state(&mut cx).error.is_some());
        assert_eq!(
            std::fs::read_to_string(destination).expect("original summary"),
            text
        );
    }
}
