use super::*;
use gpui::{Role, ScrollStrategy};
use project::{
    project_view::{
        Key, ModuleKind, Node, PackageScan, ProjectView, ProjectViewInput, SourceKind, Tree, View,
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use ui::{IconPosition, PopoverMenuHandle};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Location {
    root: WorktreeId,
    key: Key,
}

#[derive(Clone)]
struct Row {
    location: Location,
    depth: usize,
}

struct Root {
    input: Arc<ProjectViewInput>,
    view: Option<Arc<ProjectView>>,
    task: Option<Task<()>>,
}

impl Drop for Root {
    fn drop(&mut self) {
        self.input.retire();
    }
}

#[derive(Default)]
struct Memory {
    selected: Option<Location>,
    expanded: HashSet<Location>,
    initialized: HashSet<WorktreeId>,
    scroll: UniformListScrollHandle,
}

impl Memory {
    fn reveal(&mut self, item: &Location, tree: &Tree) -> bool {
        let Some(mut index) = tree.position(&item.key) else {
            return false;
        };
        while let Some(parent) = tree.get(index).and_then(|node| node.parent) {
            let Some(node) = tree.get(parent) else {
                return false;
            };
            self.expanded.insert(Location {
                root: item.root,
                key: node.key.clone(),
            });
            index = parent;
        }
        self.selected = Some(item.clone());
        true
    }
}

#[derive(Default)]
pub(super) struct Views {
    pub(super) active: Option<View>,
    selector: PopoverMenuHandle<ContextMenu>,
    modules: Memory,
    packages: Memory,
    scans: HashMap<WorktreeId, PackageScan>,
    roots: HashMap<WorktreeId, Root>,
    order: Vec<WorktreeId>,
    rows: Vec<Row>,
    pending: Option<SelectedEntry>,
    maven: Option<(gpui::EntityId, Subscription)>,
    trust: Option<(gpui::EntityId, Subscription)>,
}

fn title(view: Option<View>) -> &'static str {
    match view {
        None => ui::t("Project"),
        Some(View::Modules) => ui::t("Modules"),
        Some(View::Packages) => ui::t("Packages"),
    }
}

impl Views {
    fn memory(&self) -> &Memory {
        match self.active {
            Some(View::Packages) => &self.packages,
            _ => &self.modules,
        }
    }

    fn memory_mut(&mut self) -> &mut Memory {
        match self.active {
            Some(View::Packages) => &mut self.packages,
            _ => &mut self.modules,
        }
    }

    fn node(&self, item: &Location) -> Option<(&Root, &Node)> {
        let root = self.roots.get(&item.root)?;
        let tree = root.view.as_ref()?.tree(self.active?);
        Some((root, tree.get(tree.position(&item.key)?)?))
    }

    fn index(&self) -> Option<usize> {
        let selected = self.memory().selected.as_ref()?;
        self.rows.iter().position(|row| row.location == *selected)
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        let Some(mode) = self.active else { return };
        let memory = match mode {
            View::Modules => &mut self.modules,
            View::Packages => &mut self.packages,
        };
        for &root in &self.order {
            let Some(model) = self.roots.get(&root).and_then(|slot| slot.view.as_ref()) else {
                continue;
            };
            let tree = model.tree(mode);
            if tree.is_empty() {
                continue;
            }
            let Some(top) = tree.position(&Key::Root) else {
                continue;
            };
            if memory.initialized.insert(root) {
                memory.expanded.insert(Location {
                    root,
                    key: Key::Root,
                });
                if let Some([only]) = tree.get(top).map(|node| node.children.as_slice())
                    && let Some(node) = tree.get(*only)
                    && node.directory
                {
                    memory.expanded.insert(Location {
                        root,
                        key: node.key.clone(),
                    });
                }
            }
            if let Some(target) = self.pending.filter(|pending| pending.worktree_id == root) {
                let item = Location {
                    root,
                    key: Key::Entry(target.entry_id),
                };
                if memory.reveal(&item, tree) {
                    self.pending = None;
                }
            }
            let mut pending = vec![(top, 0)];
            while let Some((index, depth)) = pending.pop() {
                let Some(node) = tree.get(index) else {
                    continue;
                };
                let location = Location {
                    root,
                    key: node.key.clone(),
                };
                if memory.expanded.contains(&location) {
                    pending.extend(node.children.iter().rev().map(|index| (*index, depth + 1)));
                }
                self.rows.push(Row { location, depth });
            }
        }
        if self.roots.values().all(|root| root.task.is_none()) {
            self.pending = None;
            if self.index().is_none() {
                self.memory_mut().selected = None;
            }
        }
    }

    fn scroll_to_selection(&self) {
        if let Some(index) = self.index() {
            self.memory()
                .scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }
}

impl ProjectPanel {
    pub(super) fn subscribe_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.subscribe_in(
            &self.project,
            window,
            |this, _, event, window, cx| match event {
                project::Event::WorktreeUpdatedEntries(..)
                | project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeOrderChanged
                | project::Event::WorktreePathsChanged { .. }
                | project::Event::BufferEdited { .. } => this.refresh_views(window, cx),
                _ => {}
            },
        )
        .detach();
        cx.observe_in(&self.project, window, |this, _, window, cx| {
            this.refresh_views(window, cx);
        })
        .detach();
    }

    fn supports_views(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.is_local()
            && !project.is_shared()
            && !project.is_disconnected(cx)
            && project.visible_worktrees(cx).any(|root| {
                let tree = root.read(cx);
                tree.is_local() && !tree.is_single_file()
            })
    }

    pub(super) fn refresh_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.views.active.is_none() {
            return;
        }
        if !self.supports_views(cx) {
            // A project may lose its last eligible root while focus is in the
            // editor. Return to the file tree without activating the panel.
            self.views = Views::default();
            self.context_menu.take();
            self.selection = None;
            self.marked_entries.clear();
            cx.notify();
            return;
        }
        if let Some(trust) = TrustedWorktrees::try_get_global(cx)
            && self
                .views
                .trust
                .as_ref()
                .is_none_or(|(id, _)| *id != trust.entity_id())
        {
            let subscription = cx.subscribe_in(
                &trust,
                window,
                |this, _, _: &TrustedWorktreesEvent, window, cx| {
                    this.refresh_views(window, cx);
                },
            );
            self.views.trust = Some((trust.entity_id(), subscription));
        }
        if let Some(store) = self.project.read(cx).maven_store().cloned()
            && self
                .views
                .maven
                .as_ref()
                .is_none_or(|(id, _)| *id != store.entity_id())
        {
            let subscription = cx.observe_in(&store, window, |this, _, window, cx| {
                this.refresh_views(window, cx);
            });
            self.views.maven = Some((store.entity_id(), subscription));
        }
        let project = self.project.read(cx);
        let order = project
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                (tree.is_local() && !tree.is_single_file()).then_some(tree.id())
            })
            .collect::<Vec<_>>();
        let before = self.views.roots.len();
        let mut refreshed = false;
        self.views.roots.retain(|id, slot| {
            if !order.contains(id) {
                return false;
            }
            if slot.input.is_current(project, cx) {
                return true;
            }
            if slot.view.is_some()
                && slot.task.is_none()
                && let Some(next) = slot.input.after_content_update(project, cx)
            {
                slot.input.retire();
                slot.input = Arc::new(next);
                refreshed = true;
                return true;
            }
            false
        });
        let mut changed = self.views.order != order || before != self.views.roots.len();
        for &id in &order {
            if self.views.roots.contains_key(&id) {
                continue;
            }
            let Some(source) = ProjectViewInput::capture(project, id, cx) else {
                continue;
            };
            let input = Arc::new(source);
            let load = input.load(project, cx);
            let task = cx.spawn_in(window, {
                let input = input.clone();
                async move |this, cx| {
                    let Some(view) = load.await else {
                        return;
                    };
                    this.update_in(cx, |this, window, cx| {
                        if this.views.active.is_none()
                            || !this
                                .views
                                .roots
                                .get(&id)
                                .is_some_and(|slot| Arc::ptr_eq(&slot.input, &input))
                        {
                            return;
                        }
                        if !input.is_current(this.project.read(cx), cx) {
                            this.refresh_views(window, cx);
                            return;
                        }
                        let Some(slot) = this.views.roots.get_mut(&id) else {
                            return;
                        };
                        slot.view = Some(Arc::new(view));
                        slot.task.take();
                        this.request_package_sources(window, cx);
                        this.views.rebuild();
                        this.views.scroll_to_selection();
                        cx.notify();
                    })
                    .log_err();
                }
            });
            self.views.roots.insert(
                id,
                Root {
                    input,
                    view: None,
                    task: Some(task),
                },
            );
            changed = true;
        }
        self.views
            .scans
            .retain(|id, _| self.views.roots.contains_key(id));
        if changed {
            self.views.order = order;
            self.views.rebuild();
        }
        if changed || refreshed {
            self.context_menu.take();
            cx.notify();
        }
    }

    fn request_package_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.views.active != Some(View::Packages) {
            return;
        }
        let project = self.project.read(cx);
        for (&id, slot) in &mut self.views.roots {
            if slot.task.is_some() {
                continue;
            }
            if !slot.input.has_deferred_packages() {
                self.views.scans.remove(&id);
                continue;
            }
            let scan = self.views.scans.entry(id).or_default();
            let Some(request) = slot.input.expand_package_sources(project, scan, cx) else {
                continue;
            };
            let input = slot.input.clone();
            slot.task = Some(cx.spawn_in(window, async move |panel, cx| {
                request.await;
                panel
                    .update_in(cx, |panel, window, cx| {
                        let Some(active) = panel.views.roots.get_mut(&id) else {
                            return;
                        };
                        if !Arc::ptr_eq(&active.input, &input) {
                            return;
                        }
                        active.task.take();
                        panel.refresh_views(window, cx);
                        panel.views.rebuild();
                        cx.notify();
                    })
                    .log_err();
            }));
        }
    }

    pub(super) fn root_suffix(&self, tree_id: WorktreeId, cx: &App) -> Option<SharedString> {
        let project = self.project.read(cx);
        let tree = project.worktree_for_id(tree_id, cx)?;
        let tree = tree.read(cx);
        let root = tree.abs_path();
        let mut others = project
            .visible_worktrees(cx)
            .filter_map(|other| {
                let other = other.read(cx);
                (other.id() != tree_id && other.root_name() == tree.root_name())
                    .then(|| other.abs_path())
            })
            .peekable();
        others.peek()?;
        if let Some(parent) = root.parent().and_then(Path::file_name)
            && others.all(|other| other.parent().and_then(Path::file_name) != Some(parent))
            && let Some(name) = parent
                .to_str()
                .filter(|name| !name.chars().any(char::is_control))
        {
            return Some(name.to_owned().into());
        }
        Some(format!("#{tree_id}").into())
    }

    pub(super) fn source_role(
        &self,
        tree: WorktreeId,
        relative: &RelPath,
        cx: &App,
    ) -> Option<(&'static str, Color)> {
        use project::java_project::{JavaOrigin, JavaRootKind, JavaSemanticState};
        let project = self.project.read(cx);
        if !matches!(
            project.java_semantic_state(tree, None),
            JavaSemanticState::Ready(_)
        ) {
            return None;
        }
        let model = project.java_project(tree)?.snapshot()?;
        let path = project
            .worktree_for_id(tree, cx)?
            .read(cx)
            .abs_path()
            .join(relative.as_std_path());
        let owners = model.owners(&path);
        let mut roots = owners
            .iter()
            .filter_map(|owner| model.module(&owner.module))
            .flat_map(|module| module.roots.iter().filter(|root| root.path == path));
        let root = roots.next()?;
        let first = owners.first()?;
        if owners.iter().any(|other| other.module != first.module)
            || roots.any(|other| {
                other.kind != root.kind
                    || other.test != root.test
                    || other.generated != root.generated
                    || other.source_set != root.source_set
            })
        {
            return Some((ui::t("Ambiguous ownership"), Color::Warning));
        }
        if root.generated.is_some() {
            return Some((ui::t("Generated"), Color::Muted));
        }
        if !matches!(root.kind_origin, JavaOrigin::Jdt | JavaOrigin::Build) {
            return None;
        }
        match (root.kind, root.test) {
            (JavaRootKind::Source, false) => Some((ui::t("Source directory"), Color::Accent)),
            (JavaRootKind::Source, true) => Some((ui::t("Test source directory"), Color::Success)),
            (JavaRootKind::Resource, false) => Some((ui::t("Resources"), Color::Modified)),
            (JavaRootKind::Resource, true) => Some((ui::t("Test resources"), Color::Success)),
            _ => None,
        }
    }

    pub(super) fn view_title(&self, cx: &Context<Self>) -> AnyElement {
        let current = self.views.active;
        let name = title(current);
        if !self.supports_views(cx) {
            return Label::new(name)
                .weight(FontWeight::SEMIBOLD)
                .truncate()
                .into_any_element();
        }
        let trigger = Button::new("project-view-button", name)
            .tab_index(0isize)
            .disabled(self.state.edit_state.is_some())
            .aria_role(Role::ComboBox)
            .aria_label(ui::t("Project view"))
            .aria_value(name)
            .aria_expanded(self.views.selector.is_deployed())
            .end_icon(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            );
        let panel = cx.weak_entity();
        let selector = div();
        #[cfg(test)]
        let selector = crate::project_panel_tests::observe_target(
            selector,
            || "project-view-selector".into(),
            cx,
        );
        selector
            .debug_selector(|| "project-view-selector".into())
            .child(
                PopoverMenu::new("project-view-selector-menu")
                    .with_handle(self.views.selector.clone())
                    .trigger_with_tooltip(trigger, Tooltip::text(ui::t("Switch View")))
                    .anchor(Anchor::TopLeft)
                    .menu(move |window, cx| {
                        let panel = panel.clone();
                        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for mode in [None, Some(View::Modules), Some(View::Packages)] {
                                let panel = panel.clone();
                                menu = menu.toggleable_entry(
                                    title(mode),
                                    mode == current,
                                    IconPosition::Start,
                                    None,
                                    move |window, cx| {
                                        panel
                                            .update(cx, |panel, cx| {
                                                if panel.views.active == current {
                                                    panel.choose_view(mode, window, cx);
                                                }
                                            })
                                            .log_err();
                                    },
                                );
                            }
                            menu
                        }))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn transfer_views(&mut self, previous: &mut Self) {
        self.views.active = previous.views.active;
        self.views.modules = std::mem::take(&mut previous.views.modules);
        self.views.packages = std::mem::take(&mut previous.views.packages);
        self.views.pending = previous.views.pending;
    }

    pub(super) fn choose_view(
        &mut self,
        view: Option<View>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.edit_state.is_some()
            || cx.has_active_drag()
            || !self.undo_manager.can_transfer()
        {
            return;
        }
        if self.views.active != view {
            let target = self
                .selected_sub_entry(cx)
                .map(|(tree, entry)| SelectedEntry {
                    worktree_id: tree.read(cx).id(),
                    entry_id: entry.id,
                });
            self.context_menu.take();
            self.marked_entries.clear();
            self.clear_drag_state(cx);
            self.views.active = view;
            self.views.scans.clear();
            self.views.pending = target;
            if view.is_some() {
                self.refresh_views(window, cx);
                self.request_package_sources(window, cx);
                self.views.rebuild();
                self.views.scroll_to_selection();
            } else {
                self.views.roots.clear();
                self.views.rows.clear();
                self.views.maven.take();
                self.views.trust.take();
                self.views.pending = None;
                if let Some(target) = target {
                    self.selection = None;
                    self.reveal_entry(self.project.clone(), target.entry_id, false, window, cx)
                        .log_err();
                }
            }
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }
}

impl ProjectPanel {
    pub(super) fn cycle_view(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_views(cx) {
            return;
        }
        let next = match (self.views.active, forward) {
            (None, true) | (Some(View::Packages), false) => Some(View::Modules),
            (None, false) | (Some(View::Modules), true) => Some(View::Packages),
            _ => None,
        };
        self.choose_view(next, window, cx);
    }

    pub(super) fn structure_entry<'a>(&self, cx: &'a App) -> Option<(Entity<Worktree>, &'a Entry)> {
        let selected = self.views.memory().selected.as_ref()?;
        let (root, node) = self.views.node(selected)?;
        let project = self.project.read(cx);
        let tree = project.worktree_for_id(selected.root, cx)?;
        let entry = root
            .input
            .current_entry(node.path.as_deref()?, project, cx)?;
        Some((tree, entry))
    }

    pub(super) fn follow_in_structure(
        &mut self,
        target: SelectedEntry,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mode) = self.views.active else {
            return false;
        };
        let Some(root) = self.views.roots.get(&target.worktree_id) else {
            return false;
        };
        if let Some(view) = &root.view {
            let location = Location {
                root: target.worktree_id,
                key: Key::Entry(target.entry_id),
            };
            let tree = view.tree(mode);
            let memory = match mode {
                View::Modules => &mut self.views.modules,
                View::Packages => &mut self.views.packages,
            };
            if !memory.reveal(&location, tree) {
                return false;
            }
            self.views.pending = None;
            self.views.rebuild();
            self.views.scroll_to_selection();
            cx.notify();
        } else {
            self.views.pending = Some(target);
        }
        true
    }

    fn structure_select(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.views.rows.get(index) {
            let item = row.location.clone();
            self.views.pending = None;
            self.views.memory_mut().selected = Some(item);
            self.views.scroll_to_selection();
            cx.notify();
        }
    }

    fn structure_move(&mut self, next: bool, cx: &mut Context<Self>) {
        let last = self.views.rows.len().saturating_sub(1);
        let index = match (self.views.index(), next) {
            (Some(index), true) => index.saturating_add(1).min(last),
            (Some(index), false) => index.saturating_sub(1),
            (None, true) => 0,
            (None, false) => last,
        };
        self.structure_select(index, cx);
    }

    fn structure_expand(&mut self, expand: bool, cx: &mut Context<Self>) {
        let Some(item) = self.views.memory().selected.clone() else {
            return;
        };
        let Some((root, node)) = self.views.node(&item) else {
            return;
        };
        if !root.input.is_current(self.project.read(cx), cx) {
            return;
        }
        let expanded = self.views.memory().expanded.contains(&item);
        if expanded == expand || !node.directory {
            let next = if expand {
                node.children.first().copied()
            } else {
                node.parent
            };
            if let Some(index) = next
                && let Some(view) = root.view.as_ref()
                && let Some(mode) = self.views.active
                && let Some(target) = view.tree(mode).get(index)
            {
                let target = Location {
                    root: item.root,
                    key: target.key.clone(),
                };
                self.views.memory_mut().selected = Some(target);
            }
        } else if expand {
            if node.unloaded
                && let Key::Entry(id) = item.key
                && let Some(task) = self
                    .project
                    .update(cx, |project, cx| project.expand_entry(item.root, id, cx))
            {
                task.detach_and_log_err(cx);
            }
            self.views.memory_mut().expanded.insert(item);
        } else {
            self.views.memory_mut().expanded.remove(&item);
        }
        self.views.rebuild();
        self.views.scroll_to_selection();
        cx.notify();
    }

    pub(super) fn structure_expand_all(&mut self, expanded: bool, cx: &mut Context<Self>) {
        let Some(mode) = self.views.active else {
            return;
        };
        let mut items = HashSet::default();
        if expanded {
            for (&root, slot) in &self.views.roots {
                if let Some(view) = &slot.view {
                    for node in view
                        .tree(mode)
                        .nodes()
                        .filter(|node| !node.children.is_empty())
                    {
                        items.insert(Location {
                            root,
                            key: node.key.clone(),
                        });
                    }
                }
            }
        } else if let Some(item) = self.views.memory_mut().selected.as_mut() {
            item.key = Key::Root;
        }
        self.views.memory_mut().expanded = items;
        self.views.rebuild();
        self.views.scroll_to_selection();
        cx.notify();
    }

    fn structure_copy(&self, relative: bool, cx: &mut Context<Self>) {
        let Some((tree, entry)) = self.structure_entry(cx) else {
            return;
        };
        let path = if relative {
            entry
                .path
                .display(self.project.read(cx).path_style(cx))
                .into_owned()
        } else {
            tree.read(cx)
                .absolutize(&entry.path)
                .to_string_lossy()
                .into_owned()
        };
        cx.write_to_clipboard(ClipboardItem::new_string(path));
    }

    fn structure_owner(&self, cx: &App) -> Option<(ProjectPath, ModuleKind)> {
        let item = self.views.memory().selected.as_ref()?;
        let (root, node) = self.views.node(item)?;
        let entry = root
            .input
            .current_entry(node.module.as_deref()?, self.project.read(cx), cx)?;
        let mut parent = node;
        let kind = loop {
            if let Key::Module(_, kind) = parent.key {
                break kind;
            }
            parent = root
                .view
                .as_ref()?
                .tree(self.views.active?)
                .get(parent.parent?)?;
        };
        Some((
            ProjectPath {
                worktree_id: item.root,
                path: entry.path.clone(),
            },
            kind,
        ))
    }

    fn show_structure_owner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, kind)) = self.structure_owner(cx) else {
            return;
        };
        let manifest = match kind {
            ModuleKind::Cargo => Some("Cargo.toml"),
            ModuleKind::Npm => Some("package.json"),
            _ => None,
        };
        if let Some(name) = manifest {
            let Some(item) = self.views.memory().selected.as_ref() else {
                return;
            };
            let Some((root, _)) = self.views.node(item) else {
                return;
            };
            let Ok(name) = RelPath::from_unix_str(name) else {
                return;
            };
            let path = target.path.join(name);
            if let Some(entry) = root.input.current_entry(&path, self.project.read(cx), cx)
                && entry.is_file()
            {
                self.open_entry(entry.id, true, false, cx);
            }
        } else {
            self.focus_handle.dispatch_action(
                &workspace::OpenProjectStructure {
                    target: Some(target),
                    directory_role: None,
                },
                window,
                cx,
            );
        }
    }

    fn structure_open(&mut self, preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.views.memory().selected.as_ref() else {
            return;
        };
        let Some((_, node)) = self.views.node(item) else {
            return;
        };
        if node.directory {
            self.structure_expand(!self.views.memory().expanded.contains(item), cx);
        } else if matches!(node.key, Key::Library(..)) {
            self.show_structure_owner(window, cx);
        } else if let Some((_, entry)) = self.structure_entry(cx) {
            let preview =
                preview && PreviewTabsSettings::get_global(cx).enable_preview_from_project_panel;
            self.open_entry(entry.id, !preview, preview, cx);
        }
    }

    fn structure_menu(
        &mut self,
        position: Option<Point<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.views.memory().selected.clone() else {
            return;
        };
        let Some((root, node)) = self.views.node(&selected) else {
            return;
        };
        let mut actions = Vec::new();
        if node.directory || self.structure_entry(cx).is_some() {
            actions.push((
                if node.directory {
                    if self.views.memory().expanded.contains(&selected) {
                        ui::t("Collapse")
                    } else {
                        ui::t("Expand")
                    }
                } else {
                    ui::t("Open")
                },
                StructureAction::Open,
            ));
        }
        if node.path.is_some()
            && let Some((_, entry)) = self.structure_entry(cx)
        {
            actions.push((ui::t("Show in Project"), StructureAction::Reveal));
            actions.push((ui::t("Copy Relative Path"), StructureAction::Copy));
            if self.can_show_local_history(entry, cx) {
                actions.push((ui::t("Local History"), StructureAction::LocalHistory));
            }
        }
        if let Some((_, kind)) = self.structure_owner(cx) {
            let title = if matches!(kind, ModuleKind::Cargo | ModuleKind::Npm) {
                ui::t("Open Package Manifest")
            } else {
                ui::t("Show in Project Structure")
            };
            actions.push((title, StructureAction::Owner));
        }
        if actions.is_empty() {
            return;
        }
        let mode = self.views.active;
        let input = root.input.clone();
        let panel = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (name, action) in actions {
                let item = selected.clone();
                let input = input.clone();
                let panel = panel.clone();
                menu = menu.entry(name, None, move |window, cx| {
                    panel
                        .update(cx, |panel, cx| {
                            if panel.views.active != mode
                                || panel.views.memory().selected.as_ref() != Some(&item)
                                || !panel
                                    .views
                                    .node(&item)
                                    .is_some_and(|(slot, _)| Arc::ptr_eq(&slot.input, &input))
                                || !input.is_current(panel.project.read(cx), cx)
                            {
                                return;
                            }
                            match action {
                                StructureAction::Open => panel.structure_open(false, window, cx),
                                StructureAction::Reveal => panel.choose_view(None, window, cx),
                                StructureAction::Copy => panel.structure_copy(true, cx),
                                StructureAction::LocalHistory => panel.show_local_history(
                                    &editor::actions::ShowLocalHistory,
                                    window,
                                    cx,
                                ),
                                StructureAction::Owner => panel.show_structure_owner(window, cx),
                            }
                        })
                        .log_err();
                });
            }
            menu
        });
        let position = position.unwrap_or_else(|| {
            menu.update(cx, |menu, cx| menu.select_first(&SelectFirst, window, cx));
            let handle = &self.views.memory().scroll;
            let viewport = handle.viewport();
            let row = self.views.index().unwrap_or_default();
            let height = self.entry_row_height().unwrap_or(px(24.));
            let top = viewport.top() + handle.offset().y + height * (row + 1) as f32;
            point(
                viewport.left() + px(18.),
                top.min(viewport.bottom()).max(viewport.top()),
            )
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
                if this
                    .context_menu
                    .as_ref()
                    .is_some_and(|active| active.menu == *menu)
                {
                    if menu.focus_handle(cx).contains_focused(window, cx) {
                        window.focus(&this.focus_handle, cx);
                    }
                    this.context_menu.take();
                    cx.notify();
                }
            });
        self.context_menu = Some(DeployedContextMenu {
            menu,
            position,
            anchor: None,
            _subscription: subscription,
        });
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum StructureAction {
    Open,
    Reveal,
    Copy,
    LocalHistory,
    Owner,
}

impl ProjectPanel {
    fn structure_row(&self, index: usize, window: &Window, cx: &Context<Self>) -> AnyElement {
        let Some(row) = self.views.rows.get(index) else {
            return div().into_any_element();
        };
        let Some((root, node)) = self.views.node(&row.location) else {
            return div().into_any_element();
        };
        let expanded = self.views.memory().expanded.contains(&row.location);
        let active = self.views.memory().selected.as_ref() == Some(&row.location);
        let focused = self.focus_handle.contains_focused(window, cx);
        let colors = cx.theme().colors();
        let mut name = node.title.clone();
        let mut detail = node.detail.clone();
        let mut color = Color::Muted;

        let mut purpose = None;
        let icon = match &node.key {
            Key::Root => {
                detail = self.root_suffix(row.location.root, cx);
                Icon::new(IconName::FolderOpen)
            }
            Key::Module(_, kind) => {
                color = Color::Accent;
                match kind {
                    ModuleKind::Maven => Icon::new(IconName::Maven),
                    _ => Icon::new(IconName::Blocks),
                }
            }
            Key::Package(_) => {
                if name.is_empty() {
                    name = ui::t("Default package").into();
                }
                Icon::new(IconName::Box)
            }
            Key::Conflict(_) => {
                if name.is_empty() {
                    name = ui::t("Project").into();
                }
                detail = Some(ui::t("Ambiguous ownership").into());
                color = Color::Warning;
                Icon::new(IconName::CircleAlert)
            }
            Key::Libraries(..) => {
                name = ui::t("Dependencies").into();
                Icon::new(IconName::Book)
            }
            Key::Library(_, _, library) => {
                purpose = Some(if library.sources.is_some() {
                    ui::t("Sources attached")
                } else if library.binary.is_none() {
                    ui::t("Declared")
                } else {
                    ui::t("Library")
                });
                if library.test {
                    color = Color::Success;
                }
                Icon::new(if library.binary.is_some() {
                    IconName::MavenLibrary
                } else {
                    IconName::Box
                })
            }
            Key::Entry(_) if node.directory => {
                if expanded {
                    color = Color::Accent;
                }
                Icon::new(if expanded {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                })
            }
            Key::Entry(_) => node
                .path
                .as_ref()
                .and_then(|path| FileIcons::get_icon(path.as_std_path(), cx))
                .map(Icon::from_path)
                .unwrap_or_else(|| Icon::new(IconName::File)),
        };
        if let Some(source) = &node.source {
            let role = match (source.generated, source.kind, source.test) {
                (true, _, _) => {
                    color = Color::Muted;
                    ui::t("Generated")
                }
                (_, SourceKind::Unknown, _) => ui::t("Unknown"),
                (_, SourceKind::Resource, false) => {
                    color = Color::Modified;
                    ui::t("Resources")
                }
                (_, SourceKind::Resource, true) => {
                    color = Color::Success;
                    ui::t("Test resources")
                }
                (_, SourceKind::Code, true) => {
                    color = Color::Success;
                    ui::t("Test sources")
                }
                (_, SourceKind::Code, false) => {
                    color = Color::Accent;
                    ui::t("Sources")
                }
            };
            purpose = Some(role);
            if detail.is_none() {
                detail = source
                    .source_set
                    .as_deref()
                    .filter(|set| {
                        !matches!(*set, "main" | "test") && !set.chars().any(char::is_control)
                    })
                    .map(|set| set.to_owned().into());
            }
        }
        let subtitle = match (purpose, detail) {
            (Some(role), Some(detail)) => Some(SharedString::from(format!("{role} · {detail}"))),
            (Some(role), None) => Some(role.into()),
            (None, detail) => detail,
        };
        let description = subtitle
            .as_ref()
            .map(|detail| SharedString::from(format!("{name} · {detail}")))
            .unwrap_or_else(|| name.clone());
        let tooltip = if let Some(path) = &node.path {
            format!(
                "{description}\n{}",
                path.display(self.project.read(cx).path_style(cx))
            )
        } else {
            description.to_string()
        };
        let compact_origin = node
            .source
            .as_ref()
            .filter(|_| self.views.active == Some(View::Packages) && !node.directory)
            .and_then(|source| {
                let tree = self
                    .project
                    .read(cx)
                    .worktree_for_id(row.location.root, cx)?;
                let root = tree.read(cx).abs_path();
                let path = source.directory.strip_prefix(&root).ok()?;
                Some(SharedString::from(path.to_string_lossy().into_owned()))
            });
        let item = row.location.clone();
        let input = root.input.clone();
        let context = item.clone();
        let menu_input = input.clone();
        let expandable = node.directory && (node.unloaded || !node.children.is_empty());
        let indent = ProjectPanelSettings::get_global(cx).indent_size * row.depth as f32;
        h_flex()
            .id(("structure-row", index))
            .debug_selector(move || format!("project-structure-row-{index}"))
            .role(Role::TreeItem)
            .aria_label(description)
            .aria_level(row.depth + 1)
            .aria_selected(active)
            .when(expandable, |el| el.aria_expanded(expanded))
            .h(rems(1.65))
            .w_full()
            .gap_1()
            .pr_1()
            .pl(px(indent) + px(3.))
            .rounded_sm()
            .cursor_pointer()
            .overflow_hidden()
            .map(|el| {
                if active {
                    el.bg(if focused {
                        colors.element_selected
                    } else {
                        colors.element_active
                    })
                } else {
                    el.hover(|style| style.bg(colors.element_hover))
                }
            })
            .child(div().flex_none().w(rems(0.8)).when(expandable, |el| {
                el.child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
                )
            }))
            .child(icon.size(IconSize::Small).color(color))
            .map(|el| {
                if let Some(origin) = compact_origin {
                    // Against a narrow dock the full role and module name can
                    // hide the one part distinguishing identical package files.
                    el.child(
                        gpui::container_query(move |size, window, _| {
                            let tight = size.width < window.rem_size() * 15.;
                            let description = if tight {
                                origin
                            } else {
                                subtitle.unwrap_or(origin)
                            };
                            h_flex()
                                .size_full()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_none()
                                        .max_w(gpui::relative(0.60))
                                        .overflow_hidden()
                                        .child(Label::new(name).truncate_middle()),
                                )
                                .child(
                                    div().flex_1().min_w_0().overflow_hidden().child(
                                        Label::new(description)
                                            .size(if tight {
                                                LabelSize::XSmall
                                            } else {
                                                LabelSize::Small
                                            })
                                            .color(Color::Muted)
                                            .truncate_middle(),
                                    ),
                                )
                        })
                        .flex_1()
                        .min_w_0(),
                    )
                } else {
                    el.child(Label::new(name).truncate())
                        .when_some(subtitle, |el, detail| {
                            el.child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        })
                }
            })
            .tooltip(Tooltip::text(tooltip))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.is_right_click() || !this.valid_row(index, &item, &input, cx) {
                        return;
                    }
                    window.focus(&this.focus_handle, cx);
                    this.structure_select(index, cx);
                    if expandable && event.click_count() == 1 {
                        this.structure_expand(!expanded, cx);
                    } else if !expandable && event.click_count() > 1 {
                        this.structure_open(false, window, cx);
                    } else if matches!(item.key, Key::Entry(_))
                        && !expandable
                        && PreviewTabsSettings::get_global(cx).enable_preview_from_project_panel
                    {
                        this.structure_open(true, window, cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.valid_row(index, &context, &menu_input, cx) {
                        this.structure_select(index, cx);
                        this.structure_menu(Some(event.position), window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .into_any_element()
    }

    fn valid_row(
        &self,
        index: usize,
        item: &Location,
        input: &Arc<ProjectViewInput>,
        cx: &App,
    ) -> bool {
        self.views
            .rows
            .get(index)
            .is_some_and(|row| &row.location == item)
            && self
                .views
                .node(item)
                .is_some_and(|(slot, _)| Arc::ptr_eq(input, &slot.input))
            && input.is_current(self.project.read(cx), cx)
    }

    pub(super) fn render_structure(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let handle = &self.views.memory().scroll;
        let loading = self.views.roots.values().any(|slot| slot.task.is_some());
        let incomplete = self.views.roots.values().any(|slot| {
            slot.view.as_ref().is_some_and(|view| view.incomplete)
                || (self.views.active == Some(View::Packages)
                    && slot.task.is_none()
                    && slot.input.has_deferred_packages())
        });
        let empty = if loading {
            ui::t("Loading project…")
        } else if self.views.roots.is_empty() {
            ui::t("Restricted Mode")
        } else if self.views.active == Some(View::Packages) {
            ui::t("No packages found")
        } else {
            ui::t("No modules found")
        };
        let header = ui::tool_window_header(ui::t("Project"), cx)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.view_title(cx)),
            )
            .child(
                IconButton::toolbar(
                    "structure-reveal",
                    IconName::Crosshair,
                    ui::t("Reveal Active File"),
                )
                .icon_color(Color::Muted)
                .disabled(self.project.read(cx).active_entry().is_none())
                .tooltip(Tooltip::text(ui::t("Reveal Active File")))
                .on_click(cx.listener(|panel, _, window, cx| panel.reveal_active_file(window, cx))),
            )
            .child(
                IconButton::toolbar(
                    "structure-collapse",
                    IconName::ListCollapse,
                    ui::t("Collapse All"),
                )
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text(ui::t("Collapse All")))
                .on_click(cx.listener(|panel, _, _, cx| panel.structure_expand_all(false, cx))),
            )
            .child(
                IconButton::toolbar(
                    "close-project-panel",
                    IconName::Dash,
                    ui::t("Hide Tool Window"),
                )
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text(ui::t("Hide Tool Window")))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
            );
        v_flex()
            .id("project-panel")
            .size_full()
            .relative()
            .key_context(self.dispatch_context(window, cx))
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|this, _: &NextView, window, cx| this.cycle_view(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PreviousView, window, cx| {
                    this.cycle_view(false, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.structure_move(true, cx)))
            .on_action(
                cx.listener(|this, _: &SelectPrevious, _, cx| this.structure_move(false, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.structure_select(0, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| {
                this.structure_select(this.views.rows.len().saturating_sub(1), cx)
            }))
            .on_action(
                cx.listener(|this, _: &ExpandSelectedEntry, _, cx| this.structure_expand(true, cx)),
            )
            .on_action(cx.listener(|this, _: &CollapseSelectedEntry, _, cx| {
                this.structure_expand(false, cx)
            }))
            .on_action(cx.listener(|this, _: &CollapseAllEntries, _, cx| {
                this.structure_expand_all(false, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ExpandAllEntries, _, cx| {
                    this.structure_expand_all(true, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &Open, window, cx| this.structure_open(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenPermanent, window, cx| {
                this.structure_open(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &Confirm, window, cx| this.structure_open(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenContextMenu, window, cx| {
                this.structure_menu(None, window, cx)
            }))
            .on_action(cx.listener(Self::show_local_history))
            .on_action(cx.listener(Self::show_recent_changes))
            .on_action(cx.listener(
                |this, _: &zed_actions::workspace::CopyRelativePath, _, cx| {
                    this.structure_copy(true, cx)
                },
            ))
            .on_action(
                cx.listener(|this, _: &zed_actions::workspace::CopyPath, _, cx| {
                    this.structure_copy(false, cx)
                }),
            )
            .on_action(cx.listener(Self::cancel))
            .child(header)
            .when(self.views.rows.is_empty(), |el| {
                el.child(div().p_3().child(Label::new(empty).color(Color::Muted)))
            })
            .when(!self.views.rows.is_empty(), |el| {
                el.child(
                    div()
                        .id("project-tree-wrapper")
                        .role(Role::Tree)
                        .aria_label(title(self.views.active))
                        .debug_selector(|| "project-view-tree".into())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .px(DynamicSpacing::Base04.rems(cx))
                        .child(
                            uniform_list(
                                "project-structure",
                                self.views.rows.len(),
                                cx.processor(|panel, range: Range<usize>, window, cx| {
                                    range
                                        .map(|index| panel.structure_row(index, window, cx))
                                        .collect::<Vec<_>>()
                                }),
                            )
                            .track_scroll(handle)
                            .size_full(),
                        )
                        .vertical_scrollbar_for(handle, window, cx),
                )
            })
            .when(incomplete, |el| {
                el.child(
                    div().px_2().py_1().child(
                        Label::new(ui::t("Some sources are unavailable"))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
                )
            })
            .children(self.context_menu.as_ref().map(|menu| {
                deferred(anchored().position(menu.position).child(menu.menu.clone()))
                    .with_priority(3)
            }))
    }
}

#[cfg(test)]
#[gpui::test]
async fn project_view_source_saves_reuse_ready_trees_but_manifest_changes_rebuild(
    cx: &mut gpui::TestAppContext,
) {
    let (panel, mut cx) = crate::project_panel_tests::project_view_panel(cx).await;
    cx.dispatch_action(NextView);
    cx.run_until_parked();
    let current = |cx: &gpui::VisualTestContext| {
        panel.read_with(cx, |panel, cx| {
            let slot = panel.views.roots.values().next().expect("root");
            assert!(slot.input.is_current(panel.project.read(cx), cx));
            slot.view.clone().expect("loaded")
        })
    };
    let first = current(&cx);
    let fs = panel.read_with(&cx, |panel, cx| panel.project.read(cx).fs().as_fake());
    for text in ["// saved", "pub struct Record;", "// saved again"] {
        fs.write(util::path!("/root/src/lib.rs").as_ref(), text.as_bytes())
            .await
            .expect("save");
        cx.run_until_parked();
        assert!(
            Arc::ptr_eq(&first, &current(&cx)),
            "a source save rebuilt the whole workspace"
        );
    }
    // A file watcher may report the same write again after the editor
    // requested a refresh. This produces a new index with no entry changes.
    let tree = panel.read_with(&cx, |panel, cx| {
        panel
            .project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root")
    });
    tree.update(&mut cx, |tree, cx| {
        tree.as_local_mut().expect("local").refresh_entry(
            RelPath::from_unix_str("src/lib.rs")
                .expect("source")
                .into_arc(),
            None,
            cx,
        )
    })
    .await
    .expect("refresh")
    .expect("existing file");
    cx.run_until_parked();
    assert!(Arc::ptr_eq(&first, &current(&cx)));

    fs.write(
        util::path!("/root/Cargo.toml").as_ref(),
        b"[package]\nname='replacement'\nversion='0.1.0'",
    )
    .await
    .expect("manifest");
    cx.run_until_parked();
    let changed = current(&cx);
    assert!(!Arc::ptr_eq(&first, &changed));
    assert!(
        changed
            .tree(View::Modules)
            .nodes()
            .any(|node| node.title == "replacement")
    );
    fs.insert_file(
        util::path!("/root/src/new.rs"),
        b"pub struct Added;".to_vec(),
    )
    .await;
    cx.run_until_parked();
    let extended = current(&cx);
    assert!(!Arc::ptr_eq(&changed, &extended));
    assert!(
        extended
            .tree(View::Modules)
            .nodes()
            .any(|node| node.title == "new.rs")
    );
}

#[cfg(test)]
#[gpui::test]
#[ignore = "requires an isolated source snapshot from script/bench-search.mjs"]
async fn benchmark_project_views(cx: &mut gpui::TestAppContext) {
    use gpui::VisualTestContext;
    use project::trusted_worktrees::{self, PathTrust};
    use std::time::Instant;
    use workspace::MultiWorkspace;
    let root = PathBuf::from(std::env::var_os("LUMA_SYMBOL_BENCH_ROOT").expect("isolated source"))
        .canonicalize()
        .expect("root");
    let temp = std::env::temp_dir().canonicalize().expect("scratch");
    assert!(
        root.ends_with("source")
            && !root.join(".git").exists()
            && root.parent() == temp.parent()
            && root.join("crates/project/Cargo.toml").is_file()
            && root.join("crates/project/src/project.rs").is_file()
    );
    crate::project_panel_tests::init_test_with_editor(cx);
    cx.background_executor.allow_parking();
    let fs = project::RealFs::new(None, cx.background_executor.clone());
    let started = Instant::now();
    let project = Project::test(fs, [root.as_path()], cx).await;
    let tree = cx.update(|cx| {
        if TrustedWorktrees::try_get_global(cx).is_none() {
            trusted_worktrees::init(Default::default(), cx);
        }
        let owner = project.read(cx);
        let tree = owner.visible_worktrees(cx).next().expect("project");
        let store = owner.worktree_store();
        let id = tree.read(cx).id();
        TrustedWorktrees::try_get_global(cx)
            .expect("temporary trust")
            .update(cx, |store_entity, cx| {
                store_entity.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
            });
        tree
    });
    let count = tree.read_with(cx, |tree, _| tree.snapshot().visible_file_count());
    assert!(count > 2000);
    eprintln!(
        "SYMBOL scan={:.2}ms files={count}",
        started.elapsed().as_secs_f64() * 1000.
    );
    let start = Instant::now();
    let handle = cx.open_window(gpui::size(px(1120.), px(760.)), |window, cx| {
        MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = handle
        .read_with(cx, |multi, _| multi.workspace().clone())
        .expect("workspace");
    let cx = &mut VisualTestContext::from_window(handle.into(), cx);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let panel = ProjectPanel::new(workspace, window, cx);
        workspace.add_panel(panel.clone(), window, cx);
        workspace.focus_panel::<ProjectPanel>(window, cx);
        panel
    });
    let settle = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    };
    settle(cx);
    let target = project.read_with(cx, |project, cx| {
        project
            .find_project_path(root.join("crates/project/src/project.rs"), cx)
            .expect("source")
    });
    let id = project.read_with(cx, |project, cx| {
        project.entry_for_path(&target, cx).expect("real entry").id
    });
    panel.update_in(cx, |panel, window, cx| {
        assert!(panel.views.roots.is_empty());
        panel
            .reveal_entry(project.clone(), id, false, window, cx)
            .expect("reveal");
        window.focus(&panel.focus_handle, cx);
    });
    settle(cx);
    eprintln!(
        "STAGE window_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    let start = Instant::now();
    cx.dispatch_action(NextView);
    settle(cx);
    let first = start.elapsed().as_secs_f64() * 1000.;
    let input = panel.read_with(cx, |panel, cx| {
        assert_eq!(panel.views.active, Some(View::Modules));
        let slot = panel
            .views
            .roots
            .get(&target.worktree_id)
            .expect("authorized view");
        let model = slot.view.as_ref().expect("completed");
        let modules = model.tree(View::Modules);
        let packages = model.tree(View::Packages);
        let count = modules
            .nodes()
            .filter(|node| matches!(node.key, Key::Module(_, ModuleKind::Cargo)))
            .count();
        assert!(count > 100, "workspace has {count} packages");
        let current = panel
            .selected_entry_project_path(cx)
            .expect("preserved physical selection");
        assert_eq!(current, target);
        let current_module = panel.structure_owner(cx).expect("package owner");
        assert_eq!(current_module.1, ModuleKind::Cargo);
        assert_eq!(current_module.0.path.as_unix_str(), "crates/project");
        eprintln!(
            "SYMBOL views_ready_ms={first:.3} modules={count} nodes={} package_nodes={} rows={}",
            modules.nodes().count(),
            packages.nodes().count(),
            panel.views.rows.len()
        );
        slot.input.clone()
    });
    for pass in 0..12 {
        let start = Instant::now();
        let mode = if pass % 2 == 0 {
            cx.dispatch_action(NextView);
            View::Packages
        } else {
            cx.dispatch_action(PreviousView);
            View::Modules
        };
        settle(cx);
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.focus_handle.is_focused(window));
            assert_eq!(panel.views.active, Some(mode));
            assert_eq!(
                panel.selected_entry_project_path(cx).as_ref(),
                Some(&target)
            );
            let slot = panel
                .views
                .roots
                .get(&target.worktree_id)
                .expect("same worktree");
            assert!(
                Arc::ptr_eq(&input, &slot.input),
                "view switch caused an unnecessary scan"
            );
            assert!(project.read(cx).opened_buffers(cx).is_empty());
            assert!(panel.views.index().is_some());
        });
        eprintln!(
            "SYMBOL view_switch_ms={elapsed:.3} view={mode:?} round={pass} active=true extra_scans=0 buffers=0"
        );
    }
    let original_view = panel.read_with(cx, |panel, _| {
        panel
            .views
            .roots
            .get(&target.worktree_id)
            .and_then(|root| root.view.clone())
            .expect("project view")
    });
    let edited = RelPath::from_unix_str("crates/worktree/src/worktree.rs").expect("sibling source");
    let file = root.join(edited.as_std_path());
    assert_eq!(file.canonicalize().expect("scratch file"), file);
    let original = std::fs::read(&file).expect("original bytes");
    let mut modified = original.clone();
    modified.extend_from_slice(b"\n// project view benchmark\n");
    for (operation, bytes) in [("save", &modified), ("restore", &original)] {
        let start = Instant::now();
        std::fs::write(&file, bytes).expect("isolated source write");
        let entry = tree
            .update(cx, |tree, cx| {
                tree.as_local_mut().expect("local snapshot").refresh_entry(
                    edited.into_arc(),
                    None,
                    cx,
                )
            })
            .await
            .expect("refresh")
            .expect("sibling");
        assert_eq!(entry.size, bytes.len() as u64);
        settle(cx);
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        panel.read_with(cx, |panel, cx| {
            let current = panel
                .views
                .roots
                .get(&target.worktree_id)
                .expect("same root");
            assert!(current.input.is_current(project.read(cx), cx));
            assert!(Arc::ptr_eq(
                &original_view,
                current.view.as_ref().expect("ready tree")
            ));
            assert_eq!(
                panel.selected_entry_project_path(cx).as_ref(),
                Some(&target)
            );
            assert!(project.read(cx).opened_buffers(cx).is_empty());
        });
        eprintln!(
            "SYMBOL view_update_ms={elapsed:.3} operation={operation} same_model=true buffers=0"
        );
    }
    assert_eq!(std::fs::read(&file).expect("restored bytes"), original);
    let opened = Instant::now();
    cx.dispatch_action(OpenPermanent);
    settle(cx);
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(workspace.active_project_path(cx).as_ref(), Some(&target));
        assert!(workspace.active_item_as::<Editor>(cx).is_some());
    });
    eprintln!(
        "SYMBOL view_open_ms={:.3} verified=true",
        opened.elapsed().as_secs_f64() * 1000.
    );
    cx.background_executor.forbid_parking();
}
