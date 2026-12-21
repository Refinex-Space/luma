use editor::Editor;
pub use editor::actions::ShowAnnotationProcessing;
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, PromptButton,
    PromptLevel, ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas,
    uniform_list,
};
use language::LocalFile as _;
use project::{
    Event, File, Project,
    java_annotation_processing::{ProcessingReport, ProcessingRow, RowKind},
    java_project::JavaProjectKind,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{collections::BTreeMap, ops::Range, path::PathBuf, sync::Arc};
use text::{PointUtf16, ToPointUtf16 as _};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn register(workspace: &mut Workspace, _: &mut Context<Workspace>) {
    workspace.register_action(|workspace, _: &ShowAnnotationProcessing, window, cx| {
        if let Some(item) = workspace.active_item_as::<ProcessingView>(cx) {
            item.update(cx, |view, cx| view.refresh(window, cx));
            return;
        }
        let source = active_source(workspace, cx);
        let item = if let Some(item) = workspace.item_of_type::<ProcessingView>(cx) {
            workspace.activate_item(&item, true, true, window, cx);
            item
        } else {
            let owner = cx.weak_entity();
            let project = workspace.project().clone();
            let item = cx.new(|cx| ProcessingView::new(owner, project, window, cx));
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            item
        };
        item.update(cx, |view, cx| {
            view.clear();
            view.filter = None;
            view.search.read(cx).editor().clone().clear(window, cx);
            match source {
                Ok(source) if view.allowed(cx) => {
                    view.source = Some(source);
                    view.refresh(window, cx);
                }
                Err(message) => view.error = Some(message.to_owned()),
                _ => {}
            }
            cx.notify();
        });
    });
}

struct Source {
    path: PathBuf,
    position: PointUtf16,
}

fn active_source(workspace: &Workspace, cx: &App) -> Result<Source, &'static str> {
    let choose = ui::t("Open a Java file to inspect annotation processing.");
    let editor = workspace.active_item_as::<Editor>(cx).ok_or(choose)?;
    let editor = editor.read(cx);
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
        .ok_or(choose)?;
    let document = buffer.read(cx);
    let file = File::from_dyn(document.file()).ok_or(choose)?;
    if file.path.extension() != Some("java") {
        return Err(choose);
    }
    if !file.is_local || file.is_private {
        return Err(ui::t("Choose a non-private local Java source file."));
    }
    if document.is_dirty() || document.has_conflict() {
        return Err(ui::t(
            "Save this Java file before inspecting annotation processing.",
        ));
    }
    Ok(Source {
        path: file.abs_path(cx),
        position: anchor.to_point_utf16(document),
    })
}

enum Outcome {
    Report(Arc<ProcessingReport>),
    Consent(Option<Arc<ProcessingReport>>),
    Imported,
    Location(project::Location),
}

struct ProcessingView {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    source: Option<Source>,
    report: Option<Arc<ProcessingReport>>,
    pending: Option<(&'static str, Task<()>)>,
    error: Option<String>,
    search: Entity<InputField>,
    searching: Option<Task<()>>,
    filter: Option<RowKind>,
    counts: BTreeMap<RowKind, usize>,
    matches: Vec<usize>,
    selected: usize,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
}

impl ProcessingView {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search names and paths…"))
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(0)
        });
        let owner = cx.weak_entity();
        search
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        owner.update(cx, |view, cx| view.apply_filter(cx)).log_err();
                    }
                }),
                window,
                cx,
            )
            .detach();
        cx.observe(&project, |view, _, cx| {
            if view.report.is_some() && view.current(cx).is_none() {
                view.expire(cx);
            }
        })
        .detach();
        cx.subscribe(&project, |view, project, event, cx| {
            if matches!(
                event,
                Event::Closed
                    | Event::RemoteIdChanged(_)
                    | Event::WorktreeRemoved(_)
                    | Event::WorktreePathsChanged { .. }
            ) {
                view.clear();
                cx.notify();
            } else if let Event::BufferEdited { buffer_id, .. } = event
                && (view.report.is_some() || view.pending.is_some())
                && let Some(buffer) = project.read(cx).buffer_for_id(*buffer_id, cx)
                && let Some(file) = File::from_dyn(buffer.read(cx).file())
                && file.is_local
            {
                // An edit can precede Java's next project revision, even in another pane.
                let path = file.abs_path(cx);
                if view
                    .source
                    .as_ref()
                    .is_some_and(|source| source.path == path)
                    || view.report.as_ref().is_some_and(|report| {
                        report.rows.iter().any(|row| {
                            row.location
                                .as_ref()
                                .is_some_and(|location| location.path == path)
                        })
                    })
                {
                    view.expire(cx);
                }
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |view, _, event, cx| match event {
                TrustedWorktreesEvent::Restricted(changed, _) if *changed == store => {
                    view.clear();
                    cx.notify();
                }
                TrustedWorktreesEvent::Trusted(changed, _) if *changed == store => cx.notify(),
                _ => {}
            })
            .detach();
        }
        Self {
            workspace,
            project,
            focus: cx.focus_handle(),
            source: None,
            report: None,
            pending: None,
            error: None,
            search,
            searching: None,
            filter: None,
            counts: BTreeMap::new(),
            matches: Vec::new(),
            selected: 0,
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
        }
    }

    fn allowed(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.is_local()
            && !project.is_shared()
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    }

    fn current(&self, cx: &App) -> Option<&Arc<ProcessingReport>> {
        self.report.as_ref().filter(|report| {
            self.allowed(cx) && self.project.read(cx).processing_report_current(report, cx)
        })
    }

    fn clear(&mut self) {
        self.pending = None;
        self.searching = None;
        self.source = None;
        self.report = None;
        self.matches.clear();
        self.counts.clear();
        self.error = None;
    }

    fn expire(&mut self, cx: &mut Context<Self>) {
        let source = self.source.take();
        self.clear();
        if self.allowed(cx) {
            self.source = source;
            self.error =
                Some(ui::t("The project changed. Refresh annotation processing.").to_owned());
        }
        cx.notify();
    }

    fn start(
        &mut self,
        label: &'static str,
        work: impl Future<Output = anyhow::Result<Outcome>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let task = cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            cx.update(|window, cx| {
                let target = view
                    .update(cx, |view, cx| {
                        view.pending = None;
                        cx.notify();
                        if !view.allowed(cx) {
                            view.clear();
                            return None;
                        }
                        match result {
                            Ok(Outcome::Report(report)) => view.show(report, cx),
                            Ok(Outcome::Consent(Some(report))) => view.import(report, window, cx),
                            Ok(Outcome::Consent(None)) => {}
                            Ok(Outcome::Imported) => view.refresh(window, cx),
                            Ok(Outcome::Location(location)) => {
                                if view.current(cx).is_some() {
                                    return Some((view.workspace.upgrade()?, location));
                                }
                                view.expire(cx);
                            }
                            Err(error) => view.error = Some(error.to_string()),
                        }
                        None
                    })
                    .log_err()
                    .flatten();
                // Switching tabs deactivates this item synchronously.
                if let Some((workspace, location)) = target {
                    super::jvm::navigate(workspace, location, window, cx);
                }
            })
            .log_err();
        });
        self.pending = Some((label, task));
        cx.notify();
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = &self.source else { return };
        if !self.allowed(cx) || self.pending.is_some() {
            return;
        }
        self.report = None;
        self.searching = None;
        let request = self.project.update(cx, |project, cx| {
            project.java_processing_report(source.path.clone(), source.position, cx)
        });
        self.start(
            ui::t("Reading processor configuration…"),
            async move { request.await.map(Outcome::Report) },
            window,
            cx,
        );
    }

    fn confirm_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.current(cx).cloned() else {
            return;
        };
        if self.pending.is_some() || report.build != JavaProjectKind::Gradle {
            return;
        }
        let explanation = ui::t(
            "Luma uses the Gradle Wrapper when present. Otherwise it checks user installations, GRADLE_HOME and PATH. The Wrapper may download a Gradle distribution. Gradle resolves dependencies with --offline. Configuration can run project code locally. Import does not request compilation.",
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Import annotation processors from Gradle?"),
            Some(&format!("{}\n\n{explanation}", report.module)),
            &[
                PromptButton::cancel(ui::t("Cancel")),
                PromptButton::new(ui::t("Allow once")),
            ],
            cx,
        );
        self.start(
            ui::t("Waiting for confirmation…"),
            async move { Ok(Outcome::Consent((answer.await == Ok(1)).then_some(report))) },
            window,
            cx,
        );
    }

    fn import(
        &mut self,
        approved: Arc<ProcessingReport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if approved.build != JavaProjectKind::Gradle
            || !self
                .current(cx)
                .is_some_and(|report| Arc::ptr_eq(report, &approved))
        {
            self.expire(cx);
            return;
        }
        let Some(source) = &self.source else { return };
        self.report = None;
        self.searching = None;
        let request = self.project.update(cx, |project, cx| {
            project.import_gradle_processing(source.path.clone(), cx)
        });
        self.start(
            ui::t("Importing from Gradle…"),
            async move { request.await.map(|()| Outcome::Imported) },
            window,
            cx,
        );
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.current(cx) else {
            return;
        };
        let Some(&index) = self.matches.get(self.selected) else {
            return;
        };
        if self.pending.is_some()
            || !report
                .rows
                .get(index)
                .is_some_and(|row| row.location.is_some())
        {
            return;
        }
        let request = self.project.update(cx, |project, cx| {
            project.open_processing_location(report, index, cx)
        });
        self.start(
            ui::t("Opening source…"),
            async move { request.await.map(Outcome::Location) },
            window,
            cx,
        );
    }

    fn show(&mut self, report: Arc<ProcessingReport>, cx: &mut Context<Self>) {
        if !self.project.read(cx).processing_report_current(&report, cx) {
            self.expire(cx);
            return;
        }
        self.counts.clear();
        for row in &report.rows {
            *self.counts.entry(row.kind).or_default() += 1;
        }
        self.report = Some(report);
        self.apply_filter(cx);
    }

    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.searching = None;
        self.matches.clear();
        self.selected = 0;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.detail_scroll.set_offset(Default::default());
        cx.notify();
        let Some(report) = self.current(cx).cloned() else {
            return;
        };
        let filter = self.filter;
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        if query.is_empty() && filter.is_none() {
            self.matches = (0..report.rows.len()).collect();
            return;
        }
        let search = cx.background_spawn(async move {
            report
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    (filter.is_none_or(|kind| kind == row.kind)
                        && (query.is_empty()
                            || row.title.to_lowercase().contains(&query)
                            || row.detail.to_lowercase().contains(&query)
                            || row
                                .location
                                .as_ref()
                                .and_then(|location| location.path.file_name())
                                .is_some_and(|file| {
                                    file.to_string_lossy().to_lowercase().contains(&query)
                                })))
                    .then_some(index)
                })
                .collect()
        });
        self.searching = Some(cx.spawn(async move |view, cx| {
            let matches = search.await;
            view.update(cx, |view, cx| {
                view.searching = None;
                view.matches = matches;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn select(&mut self, position: usize, cx: &mut Context<Self>) {
        if position < self.matches.len() {
            self.selected = position;
            self.detail_scroll.set_offset(Default::default());
            self.list_scroll
                .scroll_to_item(position, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.focus.is_focused(window);
        if event.keystroke.modifiers.modified()
            || self.pending.is_some()
            || self.current(cx).is_none()
            || !(root || self.search.focus_handle(cx).contains_focused(window, cx))
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "/" if root => self.search.focus_handle(cx).focus(window, cx),
            "escape" if !self.search.read(cx).text(cx).is_empty() => {
                self.search.read(cx).editor().clone().clear(window, cx)
            }
            "escape" if !root => self.focus.focus(window, cx),
            "left" | "right" if root => {
                let Some(current) = FILTERS.iter().position(|filter| *filter == self.filter) else {
                    return;
                };
                let next = if key == "left" {
                    current.saturating_sub(1)
                } else {
                    current + 1
                };
                if let Some(&filter) = FILTERS.get(next) {
                    self.choose(filter, window, cx);
                }
            }
            "up" => self.select(self.selected.saturating_sub(1), cx),
            "down" => self.select(self.selected + 1, cx),
            "home" if root => self.select(0, cx),
            "end" if root => self.select(self.matches.len().saturating_sub(1), cx),
            "enter" => self.open(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

const FILTERS: [Option<RowKind>; 7] = [
    None,
    Some(RowKind::Processor),
    Some(RowKind::Root),
    Some(RowKind::GeneratedType),
    Some(RowKind::GeneratedMember),
    Some(RowKind::Origin),
    Some(RowKind::Diagnostic),
];

fn category(kind: Option<RowKind>) -> (&'static str, IconName) {
    match kind {
        None => (ui::t("All"), IconName::ListTree),
        Some(RowKind::Processor) => (ui::t("Processors"), IconName::AtSign),
        Some(RowKind::Root) => (ui::t("Generated roots"), IconName::Folder),
        Some(RowKind::GeneratedType) => (ui::t("Generated types"), IconName::FileCode),
        Some(RowKind::GeneratedMember) => (ui::t("Generated members"), IconName::Code),
        Some(RowKind::Origin) => (ui::t("Original declarations"), IconName::Link),
        Some(RowKind::Diagnostic) => (ui::t("Diagnostics"), IconName::Warning),
    }
}

fn muted(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn empty(icon: IconName, message: impl Into<SharedString>) -> Div {
    v_flex()
        .size_full()
        .min_w_0()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap_2()
        .p_3()
        .child(
            Icon::new(icon)
                .size(IconSize::Custom(rems(1.7)))
                .color(Color::Muted),
        )
        .child(muted(message).text_center().line_clamp(4))
}

fn icon_button(id: impl Into<gpui::ElementId>, icon: IconName, title: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tab_index(0_isize)
        .aria_label(title)
        .tooltip(Tooltip::text(title))
}

impl ProcessingView {
    fn header(&self, report: Option<&ProcessingReport>, cx: &Context<Self>) -> Div {
        let file = self
            .source
            .as_ref()
            .and_then(|source| source.path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut header = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(IconName::AtSign).color(Color::Accent));
        if let Some(report) = report {
            let build = match report.build {
                JavaProjectKind::Maven => "Maven",
                JavaProjectKind::Gradle => "Gradle",
                JavaProjectKind::Eclipse => "Eclipse",
                JavaProjectKind::Plain | JavaProjectKind::Container => "Java",
            };
            let subtitle = format!("{build}  ·  {}  ·  {file}", report.source_set);
            header = header.child(
                v_flex()
                    .id("processing-module")
                    .flex_1()
                    .min_w_0()
                    .tooltip(Tooltip::text(format!("{}\n{subtitle}", report.module)))
                    .child(
                        Label::new(report.module.clone())
                            .weight(FontWeight::MEDIUM)
                            .truncate_middle(),
                    )
                    .child(muted(subtitle).truncate()),
            );
            if report.build == JavaProjectKind::Gradle {
                let import = ui::t("Import from Gradle");
                header = if self.compact {
                    header.child(
                        icon_button("processing-import", IconName::Download, import).on_click(
                            cx.listener(|view, _, window, cx| view.confirm_import(window, cx)),
                        ),
                    )
                } else {
                    header.child(
                        Button::new("processing-import", import)
                            .start_icon(Icon::new(IconName::Download).size(IconSize::Small))
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.confirm_import(window, cx)),
                            ),
                    )
                };
            }
        } else {
            header = header.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(file).truncate_middle()),
            );
        }
        header.child(
            icon_button("processing-refresh", IconName::RotateCw, ui::t("Refresh"))
                .on_click(cx.listener(|view, _, window, cx| view.refresh(window, cx))),
        )
    }

    fn choose(&mut self, filter: Option<RowKind>, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        self.filter = filter;
        self.apply_filter(cx);
    }

    fn count(&self, filter: Option<RowKind>) -> usize {
        match filter {
            Some(kind) => self.counts.get(&kind).copied().unwrap_or(0),
            None => self.report.as_ref().map_or(0, |report| report.rows.len()),
        }
    }

    fn sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        v_flex()
            .id("processing-categories")
            .w(rems(13.5))
            .h_full()
            .min_h_0()
            .flex_none()
            .p_1p5()
            .gap_0p5()
            .overflow_y_scroll()
            .bg(cx.theme().colors().panel_background)
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .children(FILTERS.into_iter().enumerate().map(|(index, filter)| {
                let (name, icon) = category(filter);
                let selected = self.filter == filter;
                let count = self.count(filter);
                let color = if filter == Some(RowKind::Diagnostic) && count > 0 {
                    Color::Warning
                } else if selected {
                    Color::Accent
                } else {
                    Color::Muted
                };
                ListItem::new(("processing-category", index))
                    .inset(true)
                    .rounded()
                    .height(rems(2.0))
                    .aria_role(gpui::Role::Button)
                    .aria_label(format!("{name} · {count}"))
                    .toggle_state(selected)
                    .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(name).size(LabelSize::Small).truncate()),
                    )
                    .end_slot(
                        muted(count.to_string())
                            .size(LabelSize::XSmall)
                            .color(color),
                    )
                    .on_click(
                        cx.listener(move |view, _, window, cx| view.choose(filter, window, cx)),
                    )
            }))
    }

    fn filter_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let owner = cx.weak_entity();
        let current = self.filter;
        let (label, icon) = category(current);
        let counts = FILTERS.map(|kind| self.count(kind));
        PopoverMenu::new("processing-menu")
            .trigger_with_tooltip(
                Button::new("processing-filter", label)
                    .start_icon(Icon::new(icon).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (filter, count) in FILTERS.into_iter().zip(counts) {
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            format!("{} · {count}", category(filter).0),
                            current == filter,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |view, cx| view.choose(filter, window, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn row(&self, position: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let index = *self.matches.get(position)?;
        let row = self.report.as_ref()?.rows.get(index)?;
        let (name, icon) = category(Some(row.kind));
        let color = match row.kind {
            RowKind::Diagnostic => Color::Warning,
            RowKind::Processor | RowKind::Origin => Color::Accent,
            _ => Color::Muted,
        };
        let description = format!("{name} · {}\n{}", row.title, row.detail);
        let selected = self.selected == position;
        Some(
            ListItem::new(("processing-row", index))
                .height(rems(3.0))
                .inset(true)
                .rounded()
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |item| {
                    item.aria_active_descendant()
                })
                .start_slot(Icon::new(icon).color(color).size(IconSize::Small))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Label::new(row.title.clone())
                                .weight(FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(muted(row.detail.clone()).truncate_middle()),
                )
                .when(row.location.is_some(), |item| {
                    item.end_slot(
                        icon_button(
                            ("processing-link", index),
                            IconName::ArrowUpRight,
                            ui::t("Open source"),
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                if view.matches.get(position) == Some(&index) {
                                    view.select(position, cx);
                                    view.open(window, cx);
                                }
                                cx.stop_propagation();
                            },
                        )),
                    )
                })
                .on_click(
                    cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                        if view.matches.get(position) == Some(&index) {
                            view.focus.focus(window, cx);
                            view.select(position, cx);
                            if event.click_count() == 2 {
                                view.open(window, cx);
                            }
                        }
                    }),
                ),
        )
    }

    fn detail(&self, row: &ProcessingRow, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (name, icon) = category(Some(row.kind));
        let title = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
            .child(div().flex_1().min_w_0().child(muted(name).truncate()))
            .when_some(row.location.as_ref(), |title, location| {
                let file = location
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let line = location.range.start.line.saturating_add(1);
                let target = format!("{file}:{line}");
                let description = format!("{} · {target}", ui::t("Open source"));
                title.child(
                    Button::new(
                        "processing-open",
                        if self.compact {
                            format!("L{line}")
                        } else {
                            target
                        },
                    )
                    .label_size(LabelSize::Small)
                    .aria_label(description.clone())
                    .tooltip(Tooltip::text(description))
                    .truncate(true)
                    .color(Color::Accent)
                    .tab_index(0_isize)
                    .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                    .on_click(cx.listener(|view, _, window, cx| view.open(window, cx))),
                )
            });
        v_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .px_3()
            .py_2()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(title)
            .child(
                v_flex()
                    .id("processing-detail")
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .max_h(rems(6.))
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .child(
                        Label::new(row.title.clone())
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM),
                    )
                    .child(muted(row.detail.clone()).buffer_font(cx))
                    .vertical_scrollbar_for(&self.detail_scroll, window, cx),
            )
    }

    fn results(
        &self,
        report: &ProcessingReport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let categories = h_flex()
            .min_w_0()
            .gap_2()
            .when(self.compact, |bar| bar.w_full().justify_between())
            .when(!self.compact, |bar| bar.flex_1())
            .when(self.compact, |bar| bar.child(self.filter_menu(cx)))
            .when(!self.compact, |bar| {
                bar.child(
                    Label::new(category(self.filter).0)
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM),
                )
                .child(div().flex_1())
            })
            .child(muted(format!(
                "{} / {}",
                self.matches.len(),
                self.count(self.filter)
            )));
        let search = h_flex()
            .gap_1()
            .min_w_0()
            .when(self.compact, |bar| bar.w_full())
            .when(!self.compact, |bar| bar.flex_1().max_w(rems(24.)))
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .when(!self.search.read(cx).text(cx).is_empty(), |bar| {
                bar.child(
                    icon_button("processing-clear", IconName::Close, ui::t("Clear search"))
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.search.read(cx).editor().clone().clear(window, cx)
                        })),
                )
            });
        let controls = if self.compact { v_flex() } else { h_flex() }
            .w_full()
            .min_w_0()
            .flex_none()
            .px_2()
            .py_1p5()
            .gap_2()
            .child(categories)
            .child(search);
        let results = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .child(controls);
        if self.searching.is_some() {
            return results.child(empty(IconName::Clock, ui::t("Searching…")));
        }
        let Some(row) = self
            .matches
            .get(self.selected)
            .and_then(|&index| report.rows.get(index))
        else {
            return results.child(empty(IconName::MagnifyingGlass, ui::t("No matches")));
        };
        let list = uniform_list(
            "processing-list",
            self.matches.len(),
            cx.processor(|view, range: Range<usize>, window, cx| {
                range
                    .filter_map(|position| view.row(position, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full();
        results
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .px_1()
                    .py_1()
                    .child(list)
                    .vertical_scrollbar_for(&self.list_scroll, window, cx),
            )
            .child(self.detail(row, window, cx))
    }
}

impl Render for ProcessingView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let mut root = v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_group()
            .key_context("AnnotationProcessing")
            .capture_key_down(cx.listener(Self::key_down))
            .bg(cx.theme().colors().editor_background)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(48.).to_pixels(window.rem_size());
                        if narrow != compact {
                            owner.update(cx, |view, cx| {
                                view.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            );
        if !self.allowed(cx) {
            return root.child(empty(
                IconName::Lock,
                ui::t("Annotation processing requires a trusted, local, unshared workspace."),
            ));
        }
        if let Some((label, _)) = &self.pending {
            return root.child(empty(IconName::Clock, *label));
        }
        let report = self.current(cx).map(Arc::as_ref);
        if self.source.is_some() {
            root = root.child(self.header(report, cx));
        }
        let Some(report) = report else {
            let message = self.error.as_deref().unwrap_or_else(|| {
                if self.source.is_some() {
                    ui::t("The project changed. Refresh annotation processing.")
                } else {
                    ui::t("Open a Java file to inspect annotation processing.")
                }
            });
            return root.child(empty(IconName::Info, message.to_owned()));
        };
        if let Some(message) = self.error.as_deref().or_else(|| {
            report
                .incomplete
                .then(|| ui::t("Some processor information is unavailable."))
        }) {
            root = root.child(
                h_flex()
                    .id("processing-notice")
                    .flex_none()
                    .min_w_0()
                    .w_full()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .tooltip(Tooltip::text(message.to_owned()))
                    .child(
                        Icon::new(IconName::Warning)
                            .color(Color::Warning)
                            .size(IconSize::Small),
                    )
                    .child(muted(message.to_owned()).color(Color::Warning).truncate()),
            );
        }
        if report.rows.is_empty() {
            let message = if report.build == JavaProjectKind::Maven {
                ui::t("No processor data. Sync the project in the Maven panel, then refresh.")
            } else {
                ui::t("No annotation processors or generated sources found.")
            };
            return root.child(empty(IconName::AtSign, message));
        }
        root.child(
            h_flex()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .when(!self.compact, |body| body.child(self.sidebar(cx)))
                .child(self.results(report, window, cx)),
        )
    }
}

impl Focusable for ProcessingView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for ProcessingView {}

impl Item for ProcessingView {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.report.is_some() {
            self.pending = None;
            cx.notify();
        }
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Annotation Processing").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::AtSign))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(feature = "test-support")]
pub fn ready(workspace: &Workspace, cx: &App) -> Option<Arc<ProcessingReport>> {
    let item = workspace.active_item_as::<ProcessingView>(cx)?;
    let view = item.read(cx);
    if view.pending.is_some() || view.searching.is_some() {
        return None;
    }
    view.current(cx).cloned()
}

#[cfg(feature = "test-support")]
pub fn selection(workspace: &Workspace, cx: &App) -> Option<(bool, usize, usize)> {
    ready(workspace, cx)?;
    let item = workspace.active_item_as::<ProcessingView>(cx)?;
    let view = item.read(cx);
    Some((
        view.compact,
        view.matches.len(),
        *view.matches.get(view.selected)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle, size};
    use project::trusted_worktrees::{self, PathTrust};
    use std::path::Path;
    use workspace::MultiWorkspace;

    async fn workspace(cx: &mut TestAppContext) -> WindowHandle<MultiWorkspace> {
        crate::tests::init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/processing"));
        fs.insert_tree(
            root,
            serde_json::json!({"Example.java":"/*𐐀*/class Example {}"}),
        )
        .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (trust, store, tree) = project.read_with(cx, |project, cx| {
            (
                TrustedWorktrees::try_get_global(cx).expect("trust store"),
                project.worktree_store(),
                project
                    .worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id(),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        let handle = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(handle.into(), ShowAnnotationProcessing);
        handle
    }

    fn with_item(
        handle: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
        apply: impl FnOnce(&mut ProcessingView, &mut Window, &mut Context<ProcessingView>),
    ) {
        handle
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace().read(cx);
                assert_eq!(workspace.items_of_type::<ProcessingView>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<ProcessingView>(cx)
                    .expect("processing item");
                item.update(cx, |view, cx| apply(view, window, cx));
            })
            .expect("workspace update");
    }

    fn show(view: &mut ProcessingView, cx: &mut Context<ProcessingView>) {
        assert!(view.allowed(cx));
        view.source = Some(Source {
            path: PathBuf::from(util::path!("/processing/Example.java")),
            position: PointUtf16::default(),
        });
        view.error = None;
        let rows = (0..2000)
            .map(|index| ProcessingRow {
                kind: if index % 2 == 0 {
                    RowKind::GeneratedMember
                } else {
                    RowKind::Origin
                },
                title: format!("method{index}"),
                detail: format!("Example.java · {}", index + 1),
                location: None,
            })
            .collect();
        view.show(ProcessingReport::synthetic(rows), cx);
    }

    #[gpui::test]
    async fn opens_an_editor_at_the_source_range_and_rejects_unsaved_changes(
        cx: &mut TestAppContext,
    ) {
        let handle = workspace(cx).await;
        let project = handle
            .read_with(cx, |multi, cx| multi.workspace().read(cx).project().clone())
            .expect("project");
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(util::path!("/processing/Example.java"), cx)
            })
            .await
            .expect("source buffer");
        with_item(handle, cx, |view, window, cx| {
            show(view, cx);
            let doc = buffer.read(cx);
            let range = doc.anchor_after("/*𐐀*/class ".len())
                ..doc.anchor_before("/*𐐀*/class Example".len());
            let location = project::Location {
                buffer: buffer.clone(),
                range,
            };
            view.start(
                ui::t("Opening source…"),
                async move { Ok(Outcome::Location(location)) },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        handle
            .read_with(cx, |multi, cx| {
                let source = active_source(multi.workspace().read(cx), cx).expect("Java source");
                assert_eq!(
                    source.path,
                    Path::new(util::path!("/processing/Example.java"))
                );
                assert_eq!(
                    source.position,
                    PointUtf16::new(0, "/*𐐀*/class Example".encode_utf16().count() as u32)
                );
            })
            .expect("workspace");
        buffer.update(cx, |buffer, cx| buffer.set_text("class Example {}", cx));
        cx.run_until_parked();
        handle
            .read_with(cx, |multi, cx| {
                let item = multi
                    .workspace()
                    .read(cx)
                    .item_of_type::<ProcessingView>(cx)
                    .expect("inactive processing tab");
                assert!(
                    item.read(cx).report.is_none(),
                    "source edits must expire an inactive report"
                );
            })
            .expect("workspace");
        cx.dispatch_action(handle.into(), ShowAnnotationProcessing);
        with_item(handle, cx, |view, _, _| {
            assert!(view.source.is_none() && view.report.is_none() && view.pending.is_none());
            assert_eq!(
                view.error.as_deref(),
                Some(ui::t(
                    "Save this Java file before inspecting annotation processing."
                ))
            );
        });
    }

    #[gpui::test]
    async fn filters_original_row_ids_and_resizes_in_one_workspace_item(cx: &mut TestAppContext) {
        let handle = workspace(cx).await;
        cx.dispatch_action(handle.into(), ShowAnnotationProcessing);
        with_item(handle, cx, |view, window, cx| {
            assert!(view.source.is_none() && view.pending.is_none());
            show(view, cx);
            assert_eq!(view.count(Some(RowKind::GeneratedMember)), 1000);
            view.choose(Some(RowKind::Origin), window, cx);
            let editor = view.search.read(cx).editor().clone();
            editor.set_text("missing", window, cx);
            editor.set_text("METHOD199", window, cx);
        });
        cx.simulate_window_resize(handle.into(), size(px(360.), px(580.)));
        cx.run_until_parked();
        with_item(handle, cx, |view, window, cx| {
            assert!(view.compact);
            assert_eq!(view.matches, [199, 1991, 1993, 1995, 1997, 1999]);
            view.focus.focus(window, cx);
        });
        cx.simulate_keystrokes(handle.into(), "down enter");
        cx.run_until_parked();
        with_item(handle, cx, |view, window, cx| {
            assert_eq!(view.matches.get(view.selected), Some(&1991));
            assert!(view.pending.is_none());
            view.search
                .read(cx)
                .editor()
                .clone()
                .set_text("no match", window, cx);
        });
        cx.run_until_parked();
        with_item(handle, cx, |view, _, cx| {
            assert!(view.matches.is_empty());
            view.expire(cx);
            assert!(view.matches.is_empty() && view.current(cx).is_none());
            assert!(view.error.is_some() && view.source.is_some());
        });
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn gradle_needs_per_report_consent_and_revocation_clears_the_item(
        cx: &mut TestAppContext,
    ) {
        let handle = workspace(cx).await;
        with_item(handle, cx, |view, _, cx| show(view, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        with_item(handle, cx, |view, window, cx| {
            view.confirm_import(window, cx)
        });
        let (_, detail) = cx.pending_prompt().expect("explicit Gradle confirmation");
        for term in ["Wrapper", "--offline", "PATH", "example"] {
            assert!(detail.contains(term));
        }
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        with_item(handle, cx, |view, window, cx| {
            assert!(view.pending.is_none() && view.error.is_none());
            let previous = view.current(cx).expect("report after cancel").clone();
            show(view, cx);
            view.import(previous, window, cx);
            assert!(view.current(cx).is_none() && view.pending.is_none());
            show(view, cx);
            view.confirm_import(window, cx);
            let project = view.project.read(cx);
            let store = project.worktree_store().downgrade();
            let tree = project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id();
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust store");
            trust.update(cx, |trust, cx| {
                trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx);
            });
        });
        cx.simulate_prompt_answer(ui::t("Allow once"));
        cx.run_until_parked();
        with_item(handle, cx, |view, _, cx| {
            assert!(!view.allowed(cx));
            assert!(view.source.is_none() && view.report.is_none() && view.matches.is_empty());
            assert!(view.pending.is_none() && view.error.is_none());
        });
    }
}
