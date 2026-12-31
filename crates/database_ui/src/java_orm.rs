use super::{DatabasePanel, orm_catalog};
use database_core::MappingStatus;
use editor::{
    Editor, EditorEvent, SelectionEffects, TableNavigation as _,
    actions::{GoToPersistenceMapping, ShowPersistence},
    scroll::Autoscroll,
};
use gpui::{
    Entity, EntityId, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, ScrollHandle,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas, uniform_list,
};
use language::{LocalFile as _, OffsetRangeExt as _, ToPointUtf16 as _};
use project::{
    Event, File, Project,
    java_orm::{Confidence, Kind, OrmIndex, Row, Site, Table},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{cell::Cell, collections::BTreeMap, ops::Range, path::PathBuf, rc::Rc, sync::Arc};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn register(
    workspace: &mut Workspace,
    panel: &Entity<DatabasePanel>,
    cx: &mut Context<Workspace>,
) {
    if !cx.has_global::<editor::TableNavigationProvider>() {
        cx.set_global(editor::TableNavigationProvider(orm_catalog::navigation));
    }
    let panel = panel.downgrade();
    // A late navigation must not replace a newer request at the same cursor position.
    let navigation = Rc::new(Cell::new(None));
    workspace.register_action({
        let panel = panel.clone();
        let navigation = navigation.clone();
        move |workspace, _: &ShowPersistence, window, cx| {
            navigation.set(None);
            if let Some(item) = workspace.active_item_as::<PersistenceView>(cx) {
                item.update(cx, |view, cx| view.refresh(cx));
                return;
            }
            let source = active_source(workspace, cx);
            show(workspace, &panel, source, None, window, cx);
        }
    });
    workspace.register_action(move |workspace, _: &GoToPersistenceMapping, window, cx| {
        navigation.set(None);
        if let Some(item) = workspace.active_item_as::<PersistenceView>(cx) {
            item.update(cx, |view, cx| view.open_selected(window, cx));
            return;
        }
        match active_source(workspace, cx) {
            Ok(source) if allowed(workspace.project().read(cx), cx) => {
                navigation.set(Some(go_to(workspace, panel.clone(), source, window, cx)));
            }
            source => show(workspace, &panel, source, None, window, cx),
        }
    });
}

#[derive(Clone, PartialEq, Eq)]
struct Source {
    editor: EntityId,
    buffer: EntityId,
    version: Vec<(language::ReplicaId, u32)>,
    path: PathBuf,
    position: lsp::Position,
}

impl Source {
    fn counterpart(&self, index: &OrmIndex) -> Option<Site> {
        let mut candidates = index.counterparts(&self.path, self.position);
        if candidates.len() == 1 {
            candidates.pop()
        } else {
            None
        }
    }
}

fn active_source(workspace: &Workspace, cx: &App) -> Result<Source, &'static str> {
    let choose = ui::t("Open a Java or XML file to inspect persistence mappings.");
    let editor = workspace.active_item_as::<Editor>(cx).ok_or(choose)?;
    let document = editor.read(cx);
    let (buffer, anchor) = document
        .buffer()
        .read(cx)
        .text_anchor_for_position(document.selections.newest_anchor().start, cx)
        .ok_or(choose)?;
    let buffer_id = buffer.entity_id();
    let buffer = buffer.read(cx);
    let file = File::from_dyn(buffer.file()).ok_or(choose)?;
    if !matches!(file.path.extension(), Some("java" | "xml")) || !file.is_local || file.is_private {
        return Err(choose);
    }
    if buffer.is_dirty() || buffer.has_conflict() {
        return Err(ui::t(
            "Save this file before inspecting persistence mappings.",
        ));
    }
    Ok(Source {
        editor: editor.entity_id(),
        buffer: buffer_id,
        // Saving or reloading can leave both the caret and dirty flag unchanged.
        // Keep the complete version vector without retaining the buffer's text.
        version: buffer
            .version()
            .iter()
            .map(|timestamp| (timestamp.replica_id, timestamp.value))
            .collect(),
        path: file.abs_path(cx),
        position: language::point_to_lsp(anchor.to_point_utf16(buffer)),
    })
}

fn allowed(project: &Project, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && TrustedWorktrees::try_get_global(cx).is_some()
        && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

fn go_to(
    workspace: &Workspace,
    panel: WeakEntity<DatabasePanel>,
    source: Source,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<()> {
    let project = workspace.project().clone();
    let request = project.update(cx, |project, cx| project.java_orm(source.path.clone(), cx));
    cx.spawn_in(window, async move |workspace, cx| {
        let result = request.await;
        let still_here = |workspace: &Workspace, cx: &App| {
            workspace.project() == &project
                && allowed(project.read(cx), cx)
                && active_source(workspace, cx).as_ref() == Ok(&source)
        };
        if !matches!(workspace.read_with(cx, still_here), Ok(true)) {
            return;
        }
        let open = if let Ok(index) = &result
            && project.read_with(cx, |project, cx| project.orm_current(index, cx))
            && let Some(site) = source.counterpart(index)
        {
            Some(
                project
                    .update(cx, |project, cx| {
                        project.open_orm_location(index, &site, cx)
                    })
                    .await,
            )
        } else {
            None
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                if !still_here(workspace, cx) {
                    return;
                }
                let result = match open {
                    Some(Ok(location))
                        if result
                            .as_ref()
                            .is_ok_and(|index| project.read(cx).orm_current(index, cx)) =>
                    {
                        navigate(workspace, location, window, cx);
                        return;
                    }
                    Some(Err(error)) => Err(error),
                    _ => result,
                };
                show(
                    workspace,
                    &panel,
                    Ok(source.clone()),
                    Some(result),
                    window,
                    cx,
                );
            })
            .log_err();
    })
}

fn navigate(
    workspace: &mut Workspace,
    location: project::Location,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let range = location.range.to_point(location.buffer.read(cx));
    let editor = workspace.open_project_item::<Editor>(
        None,
        location.buffer,
        true,
        true,
        true,
        true,
        window,
        cx,
    );
    editor.update(cx, |editor, cx| {
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::center()),
            window,
            cx,
            |selections| selections.select_ranges([range]),
        );
    });
}

fn show(
    workspace: &mut Workspace,
    panel: &WeakEntity<DatabasePanel>,
    source: Result<Source, &'static str>,
    loaded: Option<anyhow::Result<Arc<OrmIndex>>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let item = if let Some(item) = workspace.item_of_type::<PersistenceView>(cx) {
        workspace.activate_item(&item, true, true, window, cx);
        item
    } else {
        let project = workspace.project().clone();
        let owner = cx.weak_entity();
        let item = cx.new(|cx| PersistenceView::new(owner, project, panel.clone(), window, cx));
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        item
    };
    item.update(cx, |view, cx| {
        view.clear();
        view.filter = None;
        view.query.update(cx, |editor, cx| editor.clear(window, cx));
        if view.allowed(cx) {
            match source {
                Err(message) => view.error = Some(message.to_owned()),
                Ok(source) => {
                    view.source = Some(source);
                    if let Some(result) = loaded {
                        view.accept(result, cx);
                    } else {
                        view.refresh(cx);
                    }
                }
            }
        }
        view.focus.focus(window, cx);
        cx.notify();
    });
}

struct PersistenceView {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    panel: WeakEntity<DatabasePanel>,
    focus: FocusHandle,
    source: Option<Source>,
    index: Option<Arc<OrmIndex>>,
    loading: Option<Task<()>>,
    opening: Option<Task<()>>,
    searching: Option<Task<()>>,
    error: Option<String>,
    query: Entity<Editor>,
    filter: Option<Kind>,
    counts: BTreeMap<Kind, usize>,
    matches: Vec<usize>,
    selected: usize,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    #[cfg(feature = "test-support")]
    reveal_bounds: Rc<Cell<Option<gpui::Bounds<Pixels>>>>,
}

impl PersistenceView {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        panel: WeakEntity<DatabasePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_placeholder_text(ui::t("Search mappings and SQL…"), window, cx);
            editor
        });
        cx.subscribe(&query, |view, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                view.apply_filter(cx);
            }
        })
        .detach();
        if let Some(panel) = panel.upgrade() {
            cx.observe(&panel, |_, _, cx| cx.notify()).detach();
        }
        cx.observe(&project, |view, _, cx| {
            if !view.allowed(cx) {
                view.clear();
                cx.notify();
            } else if view.index.is_some() && view.current(cx).is_none() {
                view.expire(cx);
            }
        })
        .detach();
        cx.subscribe(&project, |view, project, event, cx| {
            match event {
                Event::Closed
                | Event::RemoteIdChanged(_)
                | Event::WorktreeRemoved(_)
                | Event::WorktreePathsChanged { .. } => {
                    view.clear();
                    cx.notify();
                }
                Event::BufferEdited { buffer_id, .. }
                    if view.index.is_some() || view.loading.is_some() =>
                {
                    if let Some(buffer) = project.read(cx).buffer_for_id(*buffer_id, cx)
                        && let Some(file) = File::from_dyn(buffer.read(cx).file())
                        && file.is_local
                        && matches!(file.path.extension(), Some("java" | "xml"))
                    {
                        // An edit in a linked mapper can invalidate even a different active buffer.
                        let path = file.abs_path(cx);
                        if view.loading.is_some()
                            || view
                                .source
                                .as_ref()
                                .is_some_and(|source| source.path == path)
                            || view.index.as_ref().is_some_and(|index| {
                                index.rows.iter().any(|row| {
                                    row.primary.path == path
                                        || row.targets.iter().any(|site| site.path == path)
                                })
                            })
                        {
                            view.expire(cx);
                        }
                    }
                }
                _ => {}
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
            panel,
            focus: cx.focus_handle(),
            source: None,
            index: None,
            loading: None,
            opening: None,
            searching: None,
            error: None,
            query,
            filter: None,
            counts: BTreeMap::new(),
            matches: Vec::new(),
            selected: 0,
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
            #[cfg(feature = "test-support")]
            reveal_bounds: Rc::default(),
        }
    }

    fn allowed(&self, cx: &App) -> bool {
        allowed(self.project.read(cx), cx)
    }

    fn current(&self, cx: &App) -> Option<&Arc<OrmIndex>> {
        self.index
            .as_ref()
            .filter(|index| self.allowed(cx) && self.project.read(cx).orm_current(index, cx))
    }

    fn clear(&mut self) {
        self.loading = None;
        self.opening = None;
        self.searching = None;
        self.source = None;
        self.index = None;
        self.error = None;
        self.counts.clear();
        self.matches.clear();
        self.selected = 0;
    }

    fn expire(&mut self, cx: &mut Context<Self>) {
        let source = self.source.take();
        self.clear();
        if self.allowed(cx) {
            self.source = source;
            self.error = Some(ui::t("Mappings changed. Save your files and refresh.").to_owned());
        }
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.allowed(cx) {
            self.clear();
            cx.notify();
            return;
        }
        let Some(source) = self.source.take() else {
            return;
        };
        self.clear();
        let request = self
            .project
            .update(cx, |project, cx| project.java_orm(source.path.clone(), cx));
        self.source = Some(source);
        self.loading = Some(cx.spawn(async move |view, cx| {
            let result = request.await;
            view.update(cx, |view, cx| {
                view.loading = None;
                view.accept(result, cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    fn accept(&mut self, result: anyhow::Result<Arc<OrmIndex>>, cx: &mut Context<Self>) {
        if !self.allowed(cx) {
            self.clear();
        } else {
            match result {
                Ok(index) if self.project.read(cx).orm_current(&index, cx) => {
                    for row in &index.rows {
                        *self.counts.entry(row.kind).or_default() += 1;
                    }
                    self.index = Some(index);
                    self.apply_filter(cx);
                }
                Ok(_) => self.expire(cx),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        cx.notify();
    }
}

impl PersistenceView {
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.searching = None;
        self.opening = None;
        self.matches.clear();
        self.selected = 0;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.detail_scroll.set_offset(Default::default());
        cx.notify();
        let Some(index) = self.current(cx).cloned() else {
            return;
        };
        let filter = self.filter;
        let query = self.query.read(cx).text(cx).trim().to_owned();
        if query.is_empty() && filter.is_none() {
            self.matches = (0..index.rows.len()).collect();
            if let Some(source) = &self.source
                && let Some(&position) = index.at(&source.path, source.position).first()
            {
                self.select(position, cx);
            }
            return;
        }
        let lookup = cx.background_spawn({
            let index = index.clone();
            async move { index.search(&query, filter) }
        });
        self.searching = Some(cx.spawn(async move |view, cx| {
            let matches = lookup.await;
            view.update(cx, |view, cx| {
                view.searching = None;
                if view
                    .current(cx)
                    .is_some_and(|active| Arc::ptr_eq(&index, active))
                {
                    view.matches = matches;
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn choose(&mut self, filter: Option<Kind>, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        self.filter = filter;
        self.apply_filter(cx);
    }

    fn select(&mut self, position: usize, cx: &mut Context<Self>) {
        if position < self.matches.len() {
            self.opening = None;
            self.selected = position;
            self.detail_scroll.set_offset(Default::default());
            self.list_scroll
                .scroll_to_item(position, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.current(cx).cloned() else {
            return;
        };
        let Some(row) = self
            .matches
            .get(self.selected)
            .and_then(|&id| index.rows.get(id))
        else {
            return;
        };
        let site = if let Some(source) = &self.source
            && let Some(target) = source.counterpart(&index)
            && row.targets.contains(&target)
        {
            target
        } else {
            row.primary.clone()
        };
        self.open(index, &site, window, cx);
    }

    fn open(
        &mut self,
        index: Arc<OrmIndex>,
        site: &Site,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.opening.is_some()
            || !self
                .current(cx)
                .is_some_and(|active| Arc::ptr_eq(active, &index))
        {
            return;
        }
        let request = self.project.update(cx, |project, cx| {
            project.open_orm_location(&index, site, cx)
        });
        self.error = None;
        self.opening = Some(cx.spawn_in(window, async move |view, cx| {
            let result = request.await;
            cx.update(|window, cx| {
                let target = view
                    .update(cx, |view, cx| {
                        view.opening = None;
                        cx.notify();
                        if !view
                            .current(cx)
                            .is_some_and(|active| Arc::ptr_eq(active, &index))
                        {
                            return None;
                        }
                        match result {
                            Ok(location) => Some((view.workspace.upgrade()?, location)),
                            Err(error) => {
                                view.error = Some(error.to_string());
                                None
                            }
                        }
                    })
                    .log_err()
                    .flatten();
                // Activating the editor synchronously deactivates this workspace item.
                if let Some((workspace, location)) = target {
                    workspace.update(cx, |workspace, cx| {
                        navigate(workspace, location, window, cx)
                    });
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.focus.is_focused(window);
        if event.keystroke.modifiers.modified()
            || self.current(cx).is_none()
            || !(root || self.query.focus_handle(cx).contains_focused(window, cx))
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "/" if root => self.query.focus_handle(cx).focus(window, cx),
            "escape" if !self.query.read(cx).text(cx).is_empty() => {
                self.query.update(cx, |editor, cx| editor.clear(window, cx));
            }
            "escape" if !root => self.focus.focus(window, cx),
            "escape" if self.filter.is_some() => self.choose(None, window, cx),
            "left" | "right" if root => {
                let choices = std::iter::once(None)
                    .chain(self.counts.keys().copied().map(Some))
                    .collect::<Vec<_>>();
                let index = choices
                    .iter()
                    .position(|&kind| kind == self.filter)
                    .unwrap_or(0);
                let next = if key == "left" {
                    index.saturating_sub(1)
                } else {
                    index + 1
                };
                if let Some(&filter) = choices.get(next) {
                    self.choose(filter, window, cx);
                }
            }
            "up" => self.select(self.selected.saturating_sub(1), cx),
            "down" => self.select(self.selected + 1, cx),
            "home" if root => self.select(0, cx),
            "end" if root => self.select(self.matches.len().saturating_sub(1), cx),
            "enter" => self.open_selected(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

fn category(kind: Option<Kind>) -> (&'static str, IconName) {
    match kind {
        None => (ui::t("All mappings"), IconName::ListTree),
        Some(Kind::Entity) => (ui::t("Entity"), IconName::Table),
        Some(Kind::Attribute) => (ui::t("Attribute"), IconName::Hash),
        Some(Kind::Relation) => (ui::t("Relationship"), IconName::Link),
        Some(Kind::Repository) => (ui::t("Repository"), IconName::Database),
        Some(Kind::Derived) => (ui::t("Derived query"), IconName::MagnifyingGlass),
        Some(Kind::Jpql) => ("JPQL", IconName::Code),
        Some(Kind::Native) => (ui::t("Native SQL"), IconName::Code),
        Some(Kind::Mapper) => (ui::t("Mapper"), IconName::ArrowRightLeft),
        Some(Kind::Statement) => (ui::t("Mapped statement"), IconName::FileCode),
        Some(Kind::ResultMap) => (ui::t("Result map"), IconName::ListTree),
        Some(Kind::Parameter) => (ui::t("Parameter"), IconName::AtSign),
        Some(Kind::Hibernate) => ("Hibernate", IconName::FileCode),
        Some(Kind::Issue) => (ui::t("Mapping issue"), IconName::Warning),
    }
}

fn confidence(value: Confidence) -> (&'static str, Color) {
    match value {
        Confidence::Confirmed => (ui::t("Confirmed"), Color::Success),
        Confidence::Inferred => (ui::t("Inferred"), Color::Muted),
        Confidence::Ambiguous => (ui::t("Ambiguous"), Color::Warning),
        Confidence::Unresolved => (ui::t("Unresolved"), Color::Warning),
    }
}

fn metadata(status: MappingStatus, explicit: bool) -> (&'static str, Color) {
    match status {
        MappingStatus::Matched => (ui::t("Found in cached metadata"), Color::Success),
        MappingStatus::MissingTable if explicit => {
            (ui::t("Table absent from cached metadata"), Color::Warning)
        }
        MappingStatus::MissingColumn if explicit => {
            (ui::t("Column absent from cached metadata"), Color::Warning)
        }
        MappingStatus::Ambiguous => (ui::t("Ambiguous metadata"), Color::Warning),
        MappingStatus::Disconnected => (ui::t("No active database"), Color::Muted),
        MappingStatus::MissingTable | MappingStatus::MissingColumn | MappingStatus::Unknown => {
            (ui::t("Unverified mapping"), Color::Muted)
        }
    }
}

fn file_location(site: &Site) -> String {
    let file = site.path.file_name().unwrap_or_default().to_string_lossy();
    format!("{file}:{}", site.range.start.line.saturating_add(1))
}

fn muted(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn empty(icon: IconName, message: impl Into<SharedString>) -> Div {
    v_flex()
        .size_full()
        .min_h_0()
        .min_w_0()
        .p_3()
        .gap_2()
        .items_center()
        .justify_center()
        .child(
            Icon::new(icon)
                .size(IconSize::Custom(rems(1.6)))
                .color(Color::Muted),
        )
        .child(muted(message).text_center().line_clamp(4))
}

impl PersistenceView {
    fn categories(&self, total: usize, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let owner = cx.weak_entity();
        let filter = self.filter;
        let (name, icon) = category(filter);
        let choices = std::iter::once((None, total))
            .chain(
                self.counts
                    .iter()
                    .map(|(&kind, &count)| (Some(kind), count)),
            )
            .collect::<Vec<_>>();
        PopoverMenu::new("persistence-categories")
            .trigger_with_tooltip(
                Button::new("persistence-filter", name)
                    .start_icon(Icon::new(icon).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .truncate(true)
                    .tab_index(0_isize),
                Tooltip::text(name),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for &(choice, count) in &choices {
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            format!("{}  ·  {count}", category(choice).0),
                            filter == choice,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |view, cx| view.choose(choice, window, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn header(&self, index: Option<&OrmIndex>, cx: &Context<Self>) -> Div {
        let file = self
            .source
            .as_ref()
            .map(|source| {
                let name = source
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("{name}:{}", source.position.line.saturating_add(1))
            })
            .unwrap_or_default();
        let refresh = ui::t("Refresh");
        let mut header = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(IconName::Database).color(Color::Accent))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(file)
                            .weight(FontWeight::MEDIUM)
                            .truncate_middle(),
                    )
                    .when_some(index, |this, index| {
                        this.child(muted(index.module.clone()).truncate_middle())
                    }),
            );
        if !self.compact && index.is_some() {
            header = header.child(self.search(cx));
        }
        header.child(
            IconButton::new("persistence-refresh", IconName::RotateCw)
                .icon_size(IconSize::Small)
                .aria_label(refresh)
                .tooltip(Tooltip::text(refresh))
                .tab_index(0_isize)
                .on_click(cx.listener(|view, _, _, cx| view.refresh(cx))),
        )
    }

    fn search(&self, cx: &Context<Self>) -> Div {
        h_flex()
            .min_w_0()
            .when(self.compact, |bar| bar.w_full())
            .when(!self.compact, |bar| bar.flex_1().max_w(rems(24.)))
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().editor_background)
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w_0().child(self.query.clone()))
            .when(!self.query.read(cx).text(cx).is_empty(), |this| {
                this.child(
                    IconButton::new("persistence-clear", IconName::Close)
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Clear search"))
                        .tooltip(Tooltip::text(ui::t("Clear search")))
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.query.update(cx, |editor, cx| editor.clear(window, cx));
                            view.query.focus_handle(cx).focus(window, cx);
                        })),
                )
            })
    }

    fn row(&self, position: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let id = *self.matches.get(position)?;
        let index = self.index.as_ref()?;
        let row = index.rows.get(id)?;
        let (kind, icon) = category(Some(row.kind));
        let (_, color) = confidence(row.confidence);
        let selected = self.selected == position;
        let label = format!("{kind}  ·  {}", file_location(&row.primary));
        let description = format!("{}\n{label}", row.title);
        let snapshot = Arc::downgrade(index);
        Some(
            ListItem::new(("persistence-row", id))
                .height(rems(3.2))
                .inset(true)
                .rounded()
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |item| {
                    item.aria_active_descendant()
                })
                .start_slot(Icon::new(icon).size(IconSize::Small).color(if selected {
                    Color::Accent
                } else {
                    Color::Muted
                }))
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
                        .child(muted(label).truncate_middle()),
                )
                .when(
                    matches!(
                        row.confidence,
                        Confidence::Unresolved | Confidence::Ambiguous
                    ),
                    |item| {
                        item.end_slot(
                            Icon::new(IconName::Warning)
                                .size(IconSize::XSmall)
                                .color(color),
                        )
                    },
                )
                .on_click(
                    cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                        if view.matches.get(position) == Some(&id)
                            && let Some(index) = snapshot.upgrade()
                            && view
                                .current(cx)
                                .is_some_and(|active| Arc::ptr_eq(active, &index))
                        {
                            view.focus.focus(window, cx);
                            view.select(position, cx);
                            if event.click_count() == 2 {
                                view.open_selected(window, cx);
                            }
                        }
                    }),
                ),
        )
    }

    fn mapping(&self, index: &Arc<OrmIndex>, row: &Row, table: &Table, cx: &Context<Self>) -> Div {
        let status = self
            .panel
            .upgrade()
            .map_or(MappingStatus::Disconnected, |panel| {
                orm_catalog::check(
                    panel.read(cx),
                    table.catalog.as_deref(),
                    table.schema.as_deref(),
                    &table.name,
                    table.column.as_deref(),
                    cx,
                )
            });
        let (message, color) = metadata(status, table.explicit);
        let name = [
            table.catalog.as_deref(),
            table.schema.as_deref(),
            Some(&table.name),
            table.column.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(".");
        let target = self
            .panel
            .upgrade()
            .filter(|_| {
                status == MappingStatus::Matched
                    && table.explicit
                    && !index.incomplete
                    && !matches!(
                        row.confidence,
                        Confidence::Ambiguous | Confidence::Unresolved
                    )
            })
            .and_then(|panel| orm_catalog::Navigator::capture(&panel, cx));
        let mut block = v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Table)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(muted(if table.explicit {
                        ui::t("Declared mapping")
                    } else {
                        ui::t("Inferred mapping")
                    })),
            )
            .child(Label::new(name).buffer_font(cx).size(LabelSize::Small))
            .child(muted(message).color(color));
        if let Some(navigator) = target {
            if !navigator.contains(table, cx) {
                return block.child(muted(ui::t("Object is outside the loaded tree")));
            }
            let view = cx.weak_entity();
            let entry = self.matches.get(self.selected).copied();
            let snapshot = Arc::downgrade(index);
            let table = table.clone();
            let button = Button::new("persistence-reveal-table", ui::t("Show in Database"))
                .start_icon(Icon::new(IconName::Database).size(IconSize::Small))
                .label_size(LabelSize::Small)
                .color(Color::Accent)
                .tab_index(0_isize)
                .aria_label(ui::t("Show in Database"))
                .on_click(move |_, window, cx| {
                    let Some(view) = view.upgrade() else {
                        return;
                    };
                    let current = view.read(cx);
                    if !current.workspace.upgrade().is_some_and(|owner| {
                        owner
                            .read(cx)
                            .active_item_as::<PersistenceView>(cx)
                            .as_ref()
                            == Some(&view)
                    }) || current.matches.get(current.selected).copied() != entry
                        || !current
                            .current(cx)
                            .is_some_and(|index| snapshot.ptr_eq(&Arc::downgrade(index)))
                    {
                        return;
                    }
                    let revealed = navigator.reveal(&table, window, cx);
                    view.update(cx, |view, cx| {
                        view.error = (!revealed).then(|| {
                            ui::t("Database metadata changed. Select the mapping again.").to_owned()
                        });
                        cx.notify();
                    });
                });
            #[cfg(feature = "test-support")]
            let button = {
                let hit = self.reveal_bounds.clone();
                div().relative().child(button).child(
                    canvas(move |bounds, _, _| hit.set(Some(bounds)), |_, _, _, _| ())
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
            };
            block = block.child(h_flex().child(button));
        }
        block
    }

    fn link(&self, index: &Arc<OrmIndex>, site: &Site, number: usize, cx: &Context<Self>) -> Div {
        let file = file_location(site);
        let full = format!("{file}  ·  {}", site.module);
        let tooltip = format!(
            "{}  ·  {}\n{}",
            ui::t("Open source"),
            full,
            site.path.display()
        );
        let label = if self.compact { file } else { full };
        let module = site.module.clone();
        let snapshot = Arc::downgrade(index);
        let site = site.clone();
        let row = self.matches.get(self.selected).copied();
        v_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .child(
                Button::new(("persistence-location", number), label)
                    .label_size(LabelSize::Small)
                    .color(Color::Accent)
                    .start_icon(Icon::new(IconName::FileCode).size(IconSize::Small))
                    .when(!self.compact, |button| {
                        button.end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                    })
                    .truncate(true)
                    .tab_index(0_isize)
                    .aria_label(tooltip.clone())
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if let Some(index) = snapshot.upgrade()
                            && view.matches.get(view.selected).copied() == row
                        {
                            view.open(index, &site, window, cx);
                        }
                    })),
            )
            .when(self.compact, |links| {
                links.child(
                    div()
                        .pl_1()
                        .min_w_0()
                        .max_w_full()
                        .child(muted(module).truncate_middle()),
                )
            })
    }

    fn detail(
        &self,
        index: &Arc<OrmIndex>,
        row: &Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (kind, icon) = category(Some(row.kind));
        let (label, color) = confidence(row.confidence);
        let details = v_flex()
            .id("persistence-detail")
            .size_full()
            .min_w_0()
            .min_h_0()
            .gap_3()
            .p_3()
            .overflow_y_scroll()
            .track_scroll(&self.detail_scroll)
            .child(
                v_flex()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(Icon::new(icon).size(IconSize::Small).color(Color::Accent))
                            .child(muted(kind))
                            .child(div().flex_1())
                            .child(muted(label).color(color)),
                    )
                    .child(Label::new(row.title.clone()).weight(FontWeight::SEMIBOLD))
                    .when(!row.detail.is_empty(), |block| {
                        block.child(muted(row.detail.clone()))
                    }),
            )
            .when_some(row.table.as_ref(), |this, table| {
                this.child(self.mapping(index, row, table, cx))
            })
            .when_some(row.sql.as_ref(), |this, sql| {
                this.child(
                    v_flex()
                        .min_w_0()
                        .w_full()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Icon::new(IconName::Code)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(muted(ui::t("Query text · read-only"))),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .w_full()
                                .p_2()
                                .rounded_md()
                                .bg(cx.theme().colors().panel_background)
                                .child(
                                    Label::new(sql.clone())
                                        .size(LabelSize::Small)
                                        .buffer_font(cx),
                                ),
                        ),
                )
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(muted(ui::t("Declaration")))
                    .child(self.link(index, &row.primary, 0, cx)),
            )
            .when(!row.targets.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .child(muted(ui::t("Related locations")))
                        .children(
                            row.targets
                                .iter()
                                .enumerate()
                                .map(|(number, site)| self.link(index, site, number + 1, cx)),
                        ),
                )
            });
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(details.vertical_scrollbar_for(&self.detail_scroll, window, cx))
    }

    fn render_mappings(
        &self,
        index: &Arc<OrmIndex>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let controls = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1p5()
            .child(self.categories(index.rows.len(), cx))
            .child(div().flex_1())
            .child(muted(format!(
                "{} / {}",
                self.matches.len(),
                index.rows.len()
            )));
        let listing = v_flex()
            .min_w_0()
            .min_h_0()
            .flex_none()
            .when(self.compact, |this| {
                this.w_full().h(gpui::relative(0.44)).border_b_1()
            })
            .when(!self.compact, |this| {
                this.h_full().w(gpui::relative(0.43)).border_r_1()
            })
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background);
        let body = if self.compact {
            v_flex()
        } else {
            div().flex().flex_row()
        }
        .w_full()
        .flex_1()
        .min_w_0()
        .min_h_0();
        let row = self
            .matches
            .get(self.selected)
            .and_then(|&id| index.rows.get(id));
        if let Some(row) = row {
            let list = uniform_list(
                "persistence-list",
                self.matches.len(),
                cx.processor(|view, range: Range<usize>, window, cx| {
                    range
                        .filter_map(|position| view.row(position, window, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.list_scroll)
            .size_full();
            let listing = listing.child(controls).child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .px_1()
                    .pb_1()
                    .child(list)
                    .vertical_scrollbar_for(&self.list_scroll, window, cx),
            );
            body.child(listing)
                .child(self.detail(index, row, window, cx))
        } else {
            let hint = if self.searching.is_some() {
                empty(IconName::Clock, ui::t("Searching…"))
            } else if index.rows.is_empty() {
                empty(IconName::Database, ui::t("No persistence mappings found."))
            } else {
                empty(IconName::MagnifyingGlass, ui::t("No matches"))
            };
            v_flex()
                .w_full()
                .min_h_0()
                .flex_1()
                .child(controls)
                .child(hint)
        }
    }
}

impl Render for PersistenceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "test-support")]
        self.reveal_bounds.set(None);
        let compact = self.compact;
        let owner = cx.entity();
        let mut root = v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_group()
            .key_context("Persistence")
            .capture_key_down(cx.listener(Self::key_down))
            .bg(cx.theme().colors().editor_background)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(46.).to_pixels(window.rem_size());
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
                ui::t("Persistence requires a trusted, local, unshared workspace."),
            ));
        }
        if self.loading.is_some() {
            return root.child(empty(
                IconName::Clock,
                ui::t("Reading persistence mappings…"),
            ));
        }
        let index = self.current(cx);
        if self.source.is_some() {
            root = root.child(self.header(index.map(Arc::as_ref), cx));
        }
        let Some(index) = index else {
            let message = self.error.as_deref().unwrap_or_else(|| {
                if self.source.is_some() {
                    ui::t("Mappings changed. Save your files and refresh.")
                } else {
                    ui::t("Open a Java or XML file to inspect persistence mappings.")
                }
            });
            return root.child(empty(IconName::Info, message.to_owned()));
        };
        if self.compact {
            root = root.child(
                div()
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .child(self.search(cx)),
            );
        }
        if let Some(message) = self.error.as_deref().or_else(|| {
            index
                .incomplete
                .then(|| ui::t("Some persistence mappings could not be verified."))
        }) {
            root = root.child(
                h_flex()
                    .id("persistence-notice")
                    .w_full()
                    .min_w_0()
                    .flex_none()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .tooltip(Tooltip::text(message.to_owned()))
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .child(muted(message.to_owned()).color(Color::Warning).truncate()),
            );
        }
        root.child(self.render_mappings(index, window, cx))
    }
}

impl Focusable for PersistenceView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for PersistenceView {}

impl Item for PersistenceView {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.opening = None;
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Persistence").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Database))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> Option<Arc<OrmIndex>> {
    let item = workspace.active_item_as::<PersistenceView>(cx)?;
    let view = item.read(cx);
    if view.loading.is_some() || view.opening.is_some() || view.searching.is_some() {
        return None;
    }
    view.current(cx).cloned()
}

#[cfg(any(test, feature = "test-support"))]
pub fn selection(workspace: &Workspace, cx: &App) -> Option<usize> {
    ready(workspace, cx)?;
    let item = workspace.active_item_as::<PersistenceView>(cx)?;
    let view = item.read(cx);
    view.matches.get(view.selected).copied()
}

#[cfg(any(test, feature = "test-support"))]
pub fn compact(workspace: &Workspace, cx: &App) -> Option<bool> {
    let item = workspace.active_item_as::<PersistenceView>(cx)?;
    Some(item.read(cx).compact)
}

#[cfg(feature = "test-support")]
pub struct MappingFixture {
    panel: Entity<DatabasePanel>,
    source: database_core::Source,
}

#[cfg(feature = "test-support")]
impl MappingFixture {
    pub fn connect(
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<Self> {
        use anyhow::{Context as _, ensure};
        let home = paths::home_dir();
        let file = home.join("customers.sqlite");
        ensure!(
            home.parent()
                .and_then(std::path::Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-spring-visual-"))
                && file.canonicalize()? == file
                && file.is_file()
                && file.metadata()?.len() < 256 * 1024,
            "Expected an isolated mapping fixture"
        );
        let panel = workspace
            .read(cx)
            .panel::<DatabasePanel>(cx)
            .context("Database panel")?;
        let source = database_core::Source {
            id: uuid::Uuid::new_v4(),
            name: "CRM".into(),
            engine: database_core::Engine::Sqlite,
            route: Default::default(),
            database: file.to_str().context("Fixture path")?.to_owned(),
            host: String::new(),
            port: 0,
            user: String::new(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        };
        panel.update(cx, |panel, cx| {
            ensure!(
                !panel.loading && panel.sources.is_empty() && panel.connections.is_empty(),
                "Expected empty fixture panel"
            );
            panel.sources.push(super::Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connect(source.clone(), String::new(), 0, window, cx);
            anyhow::Ok(())
        })?;
        Ok(Self { panel, source })
    }

    pub fn ready(&self, cx: &App) -> anyhow::Result<bool> {
        let panel = self.panel.read(cx);
        anyhow::ensure!(
            !matches!(panel.status, Some((_, Color::Error))),
            "Could not load fixture"
        );
        Ok(orm_catalog::check(panel, None, None, "customers", None, cx) == MappingStatus::Matched)
    }

    pub fn describe(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<(String, String)>>> {
        DatabasePanel::columns(
            self.panel.clone(),
            self.source.clone(),
            "customers".to_owned(),
            window,
            cx,
        )
    }

    pub fn reveal_bounds(&self, workspace: &Workspace, cx: &App) -> Option<gpui::Bounds<Pixels>> {
        workspace
            .active_item_as::<PersistenceView>(cx)?
            .read(cx)
            .reveal_bounds
            .get()
    }

    pub fn disconnect(&self, cx: &mut App) {
        self.panel.update(cx, |panel, cx| {
            panel.disconnect(self.source.id);
            cx.notify();
        });
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, size};
    use project::trusted_worktrees::{self, PathTrust};

    fn site(file: &str, line: u32) -> Site {
        Site {
            path: PathBuf::from(util::path!("/orm")).join(file),
            module: "library".to_owned(),
            range: lsp::Range::new(lsp::Position::new(line, 1), lsp::Position::new(line, 5)),
        }
    }

    fn row(line: u32) -> Row {
        Row {
            kind: if line.is_multiple_of(2) {
                Kind::Mapper
            } else {
                Kind::Statement
            },
            title: format!("find{line}"),
            detail: "BookMapper".into(),
            confidence: Confidence::Confirmed,
            sql: Some("SELECT title FROM books".into()),
            primary: site("BookMapper.java", line),
            targets: vec![site("BookMapper.xml", line)],
            table: Some(Table {
                name: "books".into(),
                catalog: None,
                schema: None,
                column: Some("title".into()),
                explicit: true,
            }),
        }
    }

    pub(crate) async fn workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let files = fs::FakeFs::new(cx.executor());
        files.insert_tree(
            util::path!("/orm"),
            serde_json::json!({"BookMapper.java":"/*𐐀*/interface BookMapper {}", "BookMapper.xml":"<mapper/>"}),
        ).await;
        let project =
            Project::test_with_worktree_trust(files, [util::path!("/orm").as_ref()], cx).await;
        let (store, tree, trust) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project
                    .worktrees(cx)
                    .next()
                    .expect("test worktree")
                    .read(cx)
                    .id(),
                TrustedWorktrees::try_get_global(cx).expect("trust store"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        (workspace, cx)
    }

    fn present(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<PersistenceView> {
        let source = Source {
            editor: workspace.entity_id(),
            buffer: workspace.entity_id(),
            version: Vec::new(),
            path: site("BookMapper.xml", 19).path,
            position: lsp::Position::new(19, 2),
        };
        let index = OrmIndex::synthetic((0..2000).map(row).collect());
        workspace.update_in(cx, |workspace, window, cx| {
            show(
                workspace,
                &WeakEntity::new_invalid(),
                Ok(source),
                Some(Ok(index)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<PersistenceView>(cx).count(), 1);
            workspace
                .active_item_as::<PersistenceView>(cx)
                .expect("active mappings")
        })
    }

    #[gpui::test]
    async fn cursor_selection_filtering_and_keyboard_keep_original_row_ids(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = workspace(cx).await;
        let item = present(&workspace, cx);
        assert_eq!(workspace.read_with(cx, selection), Some(19));
        let reopened = present(&workspace, cx);
        assert_eq!(item.entity_id(), reopened.entity_id());
        cx.simulate_resize(size(px(360.), px(580.)));
        cx.run_until_parked();
        assert_eq!(workspace.read_with(cx, compact), Some(true));
        cx.simulate_keystrokes("/");
        item.update_in(cx, |view, window, cx| {
            assert!(view.query.focus_handle(cx).is_focused(window));
            view.choose(Some(Kind::Statement), window, cx);
            view.query.update(cx, |editor, cx| {
                editor.set_text("none", window, cx);
                editor.set_text("FIND199", window, cx);
            });
        });
        cx.run_until_parked();
        item.read_with(cx, |view, _| {
            assert_eq!(view.matches, [199, 1991, 1993, 1995, 1997, 1999]);
        });
        assert_eq!(workspace.read_with(cx, selection), Some(199));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(workspace.read_with(cx, selection), Some(1991));
        cx.simulate_keystrokes("end");
        assert_eq!(workspace.read_with(cx, selection), Some(1999));
        cx.simulate_resize(size(px(1300.), px(800.)));
        cx.run_until_parked();
        assert_eq!(workspace.read_with(cx, compact), Some(false));
        item.update_in(cx, |view, window, cx| {
            view.query.update(cx, |editor, cx| {
                editor.set_text("no matching rows", window, cx)
            });
        });
        cx.run_until_parked();
        assert_eq!(workspace.read_with(cx, selection), None);
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn only_unique_counterparts_navigate_and_revocation_clears_results(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = workspace(cx).await;
        let item = present(&workspace, cx);
        let index = workspace.read_with(cx, ready).expect("synthetic mappings");
        let mut source = item.read_with(cx, |item, _| item.source.clone().expect("active origin"));
        assert_eq!(
            source.counterpart(&index),
            Some(site("BookMapper.java", 19))
        );
        source.path = site("BookMapper.java", 19).path;
        assert_eq!(source.counterpart(&index), Some(site("BookMapper.xml", 19)));
        let mut duplicate = row(19);
        duplicate.targets.push(site("Other.xml", 7));
        assert!(
            source
                .counterpart(&OrmIndex::synthetic(vec![duplicate]))
                .is_none()
        );
        let mut uncertain = row(19);
        uncertain.confidence = Confidence::Ambiguous;
        assert!(
            source
                .counterpart(&OrmIndex::synthetic(vec![uncertain]))
                .is_none()
        );
        source.position = lsp::Position::new(19, 5);
        assert!(source.counterpart(&index).is_none());

        item.update_in(cx, |view, window, cx| {
            view.choose(Some(Kind::Mapper), window, cx);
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
        cx.run_until_parked();
        assert!(workspace.read_with(cx, ready).is_none());
        item.read_with(cx, |view, _| {
            assert!(view.source.is_none() && view.index.is_none() && view.matches.is_empty());
            assert!(view.searching.is_none() && view.opening.is_none());
        });
    }

    #[gpui::test]
    async fn navigating_to_source_preserves_utf16_and_dirty_files_expire_the_item(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = workspace(cx).await;
        let item = present(&workspace, cx);
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(util::path!("/orm/BookMapper.java"), cx)
            })
            .await
            .expect("Java source");
        workspace.update_in(cx, |workspace, window, cx| {
            let document = buffer.read(cx);
            let range = document.anchor_after("/*𐐀*/interface ".len())
                ..document.anchor_before("/*𐐀*/interface BookMapper".len());
            navigate(
                workspace,
                project::Location {
                    buffer: buffer.clone(),
                    range,
                },
                window,
                cx,
            );
        });
        let source = workspace
            .read_with(cx, active_source)
            .expect("active source");
        assert_eq!(
            source.position.character,
            "/*𐐀*/interface ".encode_utf16().count() as u32
        );
        buffer.update(cx, |buffer, cx| buffer.set_text("interface Changed {}", cx));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, active_source).is_err());
        item.read_with(cx, |item, cx| {
            assert!(item.index.is_none() && item.current(cx).is_none());
            assert!(item.error.is_some());
        });
    }

    #[gpui::test]
    async fn navigation_rejects_an_edited_then_saved_or_reloaded_document(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(cx).await;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(util::path!("/orm/BookMapper.xml"), cx)
            })
            .await
            .expect("mapper source");
        workspace.update_in(cx, |workspace, window, cx| {
            let range = buffer.read(cx).anchor_after(1)..buffer.read(cx).anchor_before(7);
            navigate(
                workspace,
                project::Location {
                    buffer: buffer.clone(),
                    range,
                },
                window,
                cx,
            );
        });
        for reload in [false, true] {
            let before = workspace
                .read_with(cx, active_source)
                .expect("saved origin");
            buffer.update(cx, |buffer, cx| {
                let end = buffer.len();
                buffer.edit([(end..end, " ")], None, cx);
                if reload {
                    buffer.did_reload(
                        buffer.version(),
                        buffer.line_ending(),
                        buffer.saved_mtime(),
                        cx,
                    );
                }
            });
            if !reload {
                project
                    .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
                    .await
                    .expect("save to FakeFs");
            }
            cx.run_until_parked();
            let after = workspace
                .read_with(cx, active_source)
                .expect("current source");
            assert_eq!(before.editor, after.editor);
            assert_eq!(before.buffer, buffer.entity_id());
            assert_eq!(after.buffer, buffer.entity_id());
            assert_eq!(before.path, after.path);
            assert_eq!(before.position, after.position);
            assert_ne!(before.version, after.version);
            assert!(
                before != after,
                "a stale navigation must not survive a clean edit"
            );
        }
    }

    #[gpui::test]
    async fn editor_actions_reuse_the_item_and_never_select_a_database(cx: &mut TestAppContext) {
        let (workspace, cx) = workspace(cx).await;
        cx.update(|_, cx| cx.set_global(db::AppDatabase::test_new()));
        workspace.update_in(cx, crate::add_to_workspace);
        cx.run_until_parked();
        let (project, panel) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace.project().clone(),
                workspace
                    .panel::<DatabasePanel>(cx)
                    .expect("database panel"),
            )
        });
        for file in ["BookMapper.java", "BookMapper.xml"] {
            let path = PathBuf::from(util::path!("/orm")).join(file);
            let buffer = project
                .update(cx, |project, cx| project.open_local_buffer(&path, cx))
                .await
                .expect("local document");
            workspace.update_in(cx, |workspace, window, cx| {
                let range = buffer.read(cx).anchor_after(0)..buffer.read(cx).anchor_before(1);
                navigate(
                    workspace,
                    project::Location {
                        buffer: buffer.clone(),
                        range,
                    },
                    window,
                    cx,
                );
            });
            assert_eq!(
                workspace.read_with(cx, active_source).expect("editor").path,
                path
            );
            buffer.update(cx, |buffer, cx| buffer.set_text("changed", cx));
            if file.ends_with(".java") {
                cx.dispatch_action(ShowPersistence);
            } else {
                cx.dispatch_action(GoToPersistenceMapping);
            }
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert_eq!(workspace.items_of_type::<PersistenceView>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<PersistenceView>(cx)
                    .expect("active mappings");
                let view = item.read(cx);
                assert!(view.source.is_none() && view.loading.is_none() && view.index.is_none());
                assert_eq!(
                    view.error.as_deref(),
                    Some(ui::t(
                        "Save this file before inspecting persistence mappings."
                    ))
                );
            });
            panel.read_with(cx, |panel, _| {
                assert!(panel.selected.is_none() && panel.connections.is_empty());
                assert!(
                    panel.catalogs.is_empty()
                        && panel.query_targets.is_empty()
                        && panel.results.is_empty()
                );
            });
        }
        assert!(!cx.has_pending_prompt());
    }

    #[test]
    fn inferred_names_do_not_report_missing_database_objects() {
        let unknown = metadata(MappingStatus::Unknown, true).0;
        for status in [MappingStatus::MissingTable, MappingStatus::MissingColumn] {
            assert_eq!(metadata(status, false).0, unknown);
            assert_ne!(metadata(status, true).0, unknown);
        }
    }
}
