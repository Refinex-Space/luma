use super::*;
use std::collections::BTreeMap;
use ui::{Checkbox, ToggleState};
use workspace::notifications::NotifyTaskExt as _;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    directory: PathBuf,
    module: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Profiles,
    Profile(String),
    Project,
    Import,
    SavedModule(usize),
    SavedSources(usize),
    SavedSource(usize, usize),
    SavedDependencies(usize),
    SavedDependency(usize, usize),
    Lifecycle,
    Plugins,
    Plugin(String),
    Describe(String),
    Goal(String),
    Dependencies,
    Dependency(Vec<String>),
    Repositories,
    Repository(String),
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key(Target, Kind);

struct Node {
    key: Key,
    label: String,
    detail: String,
    icon: IconName,
    depth: usize,
    branch: bool,
    profile: Option<ToggleState>,
}

#[derive(Default)]
pub(super) struct Navigator {
    expanded: BTreeSet<Key>,
    known: BTreeSet<PathBuf>,
    pub(super) ignored: Option<Vec<PathBuf>>,
    visible: Vec<Node>,
    cursor: Option<usize>,
    scroll: UniformListScrollHandle,
    pub(super) input: bool,
}

// Effective POM order is build order. Inheritance and aggregation are independent.
fn hierarchy(model: &MavenModel, root: Option<usize>) -> BTreeMap<Option<usize>, Vec<usize>> {
    let mut paths = BTreeMap::new();
    for (index, module) in model.modules.iter().enumerate() {
        if let Some(directory) = module.directory() {
            paths
                .entry(directory)
                .and_modify(|value| *value = None)
                .or_insert(Some(index));
        }
    }
    let mut children = BTreeMap::<Option<usize>, Vec<usize>>::new();
    let mut linked = BTreeSet::new();
    for (index, module) in model.modules.iter().enumerate() {
        let Some(base) = module.directory() else {
            continue;
        };
        for path in module.aggregated_directories(base) {
            if let Some(&Some(child)) = paths.get(path.as_path())
                && Some(child) != root
                && child != index
                && linked.insert(child)
            {
                children.entry(Some(index)).or_default().push(child);
            }
        }
    }
    for index in 0..model.modules.len() {
        if Some(index) != root && !linked.contains(&index) {
            children.entry(root).or_default().push(index);
        }
    }
    children
}

impl Navigator {
    fn add(
        &mut self,
        target: &Target,
        kind: Kind,
        depth: usize,
        label: impl Into<String>,
        detail: impl Into<String>,
        icon: IconName,
        branch: bool,
    ) -> bool {
        let key = Key(target.clone(), kind);
        let expanded = branch && self.expanded.contains(&key);
        self.visible.push(Node {
            key,
            depth,
            label: label.into(),
            detail: detail.into(),
            icon,
            branch,
            profile: None,
        });
        expanded
    }

    fn empty(&mut self, target: &Target, depth: usize, label: &str) {
        self.add(target, Kind::Empty, depth, label, "", IconName::Info, false);
    }

    fn profiles(&mut self, target: &Target, model: &MavenModel, label: String) {
        if !self.add(target, Kind::Profiles, 0, label, "", IconName::Folder, true) {
            return;
        }
        let mut profiles = BTreeMap::new();
        for profile in &model.profiles {
            let state = ToggleState::from(profile.active);
            let (value, sources) = profiles.entry(&profile.id).or_insert((state, Vec::new()));
            if *value != state {
                *value = ToggleState::Indeterminate;
            }
            sources.push(match &profile.module {
                Some(module) => format!("{module} · {}", profile.source),
                None => profile.source.clone(),
            });
        }
        if profiles.is_empty() {
            self.empty(target, 1, ui::t("No Maven profiles found"));
        }
        for (id, (state, sources)) in profiles {
            self.add(
                target,
                Kind::Profile(id.clone()),
                1,
                id,
                sources.join("\n"),
                IconName::Check,
                false,
            );
            if let Some(row) = self.visible.last_mut() {
                row.profile = Some(state);
            }
        }
    }

    fn dependencies(
        &mut self,
        target: &Target,
        depth: usize,
        children: &[MavenDependency],
        path: &mut Vec<String>,
    ) {
        for dep in children {
            path.push(dep.coordinate.clone());
            let mut detail = format!("{} · {}", dep.coordinate, dep.scope);
            if dep.optional {
                detail.push_str(&format!(" · {}", ui::t("Optional")));
            }
            if self.add(
                target,
                Kind::Dependency(path.clone()),
                depth,
                format!(
                    "{}  [{}]",
                    dep.coordinate
                        .split_once(':')
                        .map_or(dep.coordinate.as_str(), |(_, name)| name),
                    dep.scope
                ),
                detail,
                IconName::MavenLibrary,
                !dep.children.is_empty(),
            ) {
                self.dependencies(target, depth + 1, &dep.children, path);
            }
            path.pop();
        }
    }

    fn sections(
        &mut self,
        target: &Target,
        depth: usize,
        module: Option<&MavenModule>,
        local: Option<&str>,
    ) {
        if self.add(
            target,
            Kind::Lifecycle,
            depth,
            ui::t("Lifecycle"),
            "",
            IconName::MavenLifecycle,
            true,
        ) {
            for phase in PHASES {
                self.add(
                    target,
                    Kind::Goal(phase.into()),
                    depth + 1,
                    phase,
                    phase,
                    IconName::MavenPhase,
                    false,
                );
            }
        }
        let Some(module) = module else { return };
        if self.add(
            target,
            Kind::Plugins,
            depth,
            ui::t("Plugins"),
            "",
            IconName::Blocks,
            true,
        ) {
            if module.plugins.is_empty() {
                self.empty(target, depth + 1, ui::t("No Maven plugins found"));
            }
            for plugin in &module.plugins {
                let title = plugin
                    .coordinate
                    .split_once(':')
                    .map_or(plugin.coordinate.as_str(), |(_, rest)| rest);
                if self.add(
                    target,
                    Kind::Plugin(plugin.coordinate.clone()),
                    depth + 1,
                    title,
                    &plugin.coordinate,
                    IconName::Blocks,
                    true,
                ) {
                    for goal in &plugin.goals {
                        let full = format!("{}:{goal}", plugin.coordinate);
                        self.add(
                            target,
                            Kind::Goal(full.clone()),
                            depth + 2,
                            goal,
                            full,
                            IconName::MavenPhase,
                            false,
                        );
                    }
                    self.add(
                        target,
                        Kind::Describe(plugin.coordinate.clone()),
                        depth + 2,
                        ui::t("Load plugin goals"),
                        &plugin.coordinate,
                        IconName::CloudDownload,
                        false,
                    );
                }
            }
        }
        if self.add(
            target,
            Kind::Dependencies,
            depth,
            ui::t("Maven Dependencies"),
            ui::t("Dependency tree"),
            IconName::MavenLibrary,
            true,
        ) {
            if module.tree.is_empty() {
                self.empty(target, depth + 1, ui::t("No dependencies"));
            }
            self.dependencies(target, depth + 1, &module.tree, &mut Vec::new());
        }
        if self.add(
            target,
            Kind::Repositories,
            depth,
            ui::t("Repositories"),
            "",
            IconName::Database,
            true,
        ) {
            if let Some(local) = local {
                self.add(
                    target,
                    Kind::Repository(String::new()),
                    depth + 1,
                    ui::t("Local repository"),
                    local,
                    IconName::Folder,
                    false,
                );
            }
            if module.repositories.is_empty() && local.is_none() {
                self.empty(target, depth + 1, ui::t("No repositories reported"));
            }
            for id in &module.repositories {
                self.add(
                    target,
                    Kind::Repository(id.clone()),
                    depth + 1,
                    id,
                    ui::t("Effective POM"),
                    IconName::Server,
                    false,
                );
            }
        }
    }

    fn reactor(
        &mut self,
        directory: &Path,
        model: Option<&MavenModel>,
        many: bool,
        local: Option<&str>,
    ) {
        let target = Target {
            directory: directory.to_owned(),
            module: None,
        };
        let root = model.and_then(|model| model.root_index(directory));
        let module = model.and_then(|model| root.and_then(|index| model.modules.get(index)));
        let name = module
            .map(|module| module.artifact_id.clone())
            .unwrap_or_else(|| {
                directory
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
        if let Some(model) = model {
            let label = ui::t("Maven Profiles");
            self.profiles(
                &target,
                model,
                if many {
                    format!("{label} · {name}")
                } else {
                    label.into()
                },
            );
            if self.known.insert(directory.to_owned()) {
                self.expanded.insert(Key(target.clone(), Kind::Project));
            }
        }
        let detail = module.map_or_else(
            || directory.display().to_string(),
            |module| format!("{}\n{}", module.coordinate(), directory.display()),
        );
        if !self.add(
            &target,
            Kind::Project,
            0,
            name,
            detail,
            IconName::Maven,
            true,
        ) {
            return;
        }
        let Some(model) = model else {
            self.add(
                &target,
                Kind::Import,
                1,
                ui::t("Import Maven project"),
                "",
                IconName::CloudDownload,
                false,
            );
            return;
        };
        self.sections(&target, 1, module, local);
        let children = hierarchy(model, root);
        let mut pending = children
            .get(&root)
            .into_iter()
            .flatten()
            .rev()
            .map(|&i| (i, 1))
            .collect::<Vec<_>>();
        let mut seen = BTreeSet::new();
        while let Some((index, depth)) = pending.pop() {
            if !seen.insert(index) {
                continue;
            }
            let Some(module) = model.modules.get(index) else {
                continue;
            };
            let target = Target {
                directory: directory.to_owned(),
                module: Some(module_id(module)),
            };
            if self.add(
                &target,
                Kind::Project,
                depth,
                &module.artifact_id,
                module.coordinate(),
                IconName::Maven,
                true,
            ) {
                self.sections(&target, depth + 1, Some(module), local);
                if let Some(children) = children.get(&Some(index)) {
                    pending.extend(children.iter().rev().map(|&child| (child, depth + 1)));
                }
            }
        }
    }

    fn restored(
        &mut self,
        directory: &Path,
        relative: &Path,
        data: &project::build_snapshot::BuildSnapshot,
    ) {
        let target = Target {
            directory: directory.to_owned(),
            module: None,
        };
        if self.known.insert(directory.to_owned()) {
            self.expanded.insert(Key(target.clone(), Kind::Project));
        }
        let Some(root) = data
            .modules
            .iter()
            .position(|module| module.directory == relative)
        else {
            return;
        };
        let module = &data.modules[root];
        if !self.add(
            &target,
            Kind::Project,
            0,
            &module.name,
            format!(
                "{}\n{}\n{}",
                module.id,
                directory.display(),
                ui::t("Last sync · Read only")
            ),
            IconName::Maven,
            true,
        ) {
            return;
        }
        for index in
            std::iter::once(root).chain((0..data.modules.len()).filter(|index| *index != root))
        {
            let module = &data.modules[index];
            let child = index != root;
            if child
                && !self.add(
                    &target,
                    Kind::SavedModule(index),
                    1,
                    &module.name,
                    format!("{}\n{}", module.id, module.directory.display()),
                    IconName::Maven,
                    true,
                )
            {
                continue;
            }
            let depth = 1 + usize::from(child);
            if !module.sources.is_empty()
                && self.add(
                    &target,
                    Kind::SavedSources(index),
                    depth,
                    format!(
                        "{}  {}",
                        ui::t("Source and resource roots"),
                        module.sources.len()
                    ),
                    "",
                    IconName::Folder,
                    true,
                )
            {
                for (position, source) in module.sources.iter().enumerate() {
                    let path = source
                        .directory
                        .strip_prefix(&module.directory)
                        .unwrap_or(&source.directory);
                    let kind = match (source.test, source.resource) {
                        (true, true) => ui::t("Test resources"),
                        (false, true) => ui::t("Resources"),
                        (true, false) => ui::t("Test sources"),
                        (false, false) => ui::t("Sources"),
                    };
                    self.add(
                        &target,
                        Kind::SavedSource(index, position),
                        depth + 1,
                        path.display().to_string(),
                        format!("{kind} · {}", source.directory.display()),
                        IconName::Folder,
                        false,
                    );
                }
            }
            if !module.dependencies.is_empty()
                && self.add(
                    &target,
                    Kind::SavedDependencies(index),
                    depth,
                    format!(
                        "{}  {}",
                        ui::t("Maven Dependencies"),
                        module
                            .dependencies
                            .iter()
                            .filter(|edge| edge.depth == Some(0))
                            .count()
                    ),
                    "",
                    IconName::MavenLibrary,
                    true,
                )
            {
                let mut visible_depth = 0;
                for (position, dependency) in module.dependencies.iter().enumerate() {
                    let Some(level) = dependency.depth else {
                        continue;
                    };
                    if level > visible_depth {
                        continue;
                    }
                    let kind = if level == 0 {
                        ui::t("Direct dependency")
                    } else {
                        ui::t("Transitive dependency")
                    };
                    let children = module
                        .dependencies
                        .get(position + 1)
                        .and_then(|edge| edge.depth)
                        .is_some_and(|next| next > level);
                    let artifact = dependency
                        .requested
                        .split_once(':')
                        .map_or(dependency.requested.as_str(), |(_, name)| name);
                    let open = self.add(
                        &target,
                        Kind::SavedDependency(index, position),
                        depth + 1 + usize::from(level),
                        format!("{artifact}  [{}]", dependency.scope),
                        format!("{}\n{kind} · {}", dependency.requested, dependency.scope),
                        IconName::MavenLibrary,
                        children,
                    );
                    visible_depth = level.saturating_add(u8::from(open));
                }
            }
        }
    }

    pub(super) fn rebuild(&mut self, store: &MavenStore) {
        self.ignored.clone_from(&store.settings().ignored_projects);
        let old = self
            .cursor
            .and_then(|index| self.visible.get(index))
            .map(|row| row.key.clone());
        self.visible.clear();
        self.known.retain(|path| {
            store
                .get(path)
                .is_some_and(|project| project.model.is_some() || project.snapshot.is_some())
        });
        self.expanded
            .retain(|key| store.get(&key.0.directory).is_some());
        let many = navigation_roots(store).nth(1).is_some();
        for project in navigation_roots(store) {
            let ignored = store.excluded(&project.directory);
            if ignored
                || (project.requires_sync()
                    && project.snapshot.is_none()
                    && project.model.is_none())
            {
                let target = Target {
                    directory: project.directory.clone(),
                    module: None,
                };
                let name = project
                    .directory
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let (label, icon) = if ignored {
                    (
                        format!("{name} · {}", ui::t("Ignored project")),
                        IconName::EyeOff,
                    )
                } else {
                    (name.into_owned(), IconName::Maven)
                };
                self.add(
                    &target,
                    Kind::Project,
                    0,
                    label,
                    project.directory.display().to_string(),
                    icon,
                    false,
                );
                continue;
            }
            if let Some(data) = &project.snapshot
                && let Ok(relative) = data.root.strip_prefix(&data.worktree)
            {
                self.restored(&project.directory, relative, &data.snapshot);
                continue;
            }
            self.reactor(
                &project.directory,
                project.model.as_deref(),
                many,
                project
                    .repository
                    .as_deref()
                    .and_then(Path::to_str)
                    .or(store.settings().local_repository.as_deref()),
            );
        }
        self.cursor =
            old.and_then(|selected| self.visible.iter().position(|node| node.key == selected));
    }
}

impl MavenPanel {
    fn select_tree_target(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.directory.as_ref() != Some(&target.directory) || self.module != target.module {
            if let Some(goals) = &self.goals {
                goals.update(cx, |editor, cx| editor.set_text("", window, cx));
            }
            self.navigator.input = false;
            self.clear_archive_filter(window, cx);
            self.directory = Some(target.directory.clone());
            self.module = target.module.clone();
            self.model = self
                .current(cx)
                .and_then(|project| project.model.as_ref())
                .map(Arc::downgrade)
                .unwrap_or_default();
            self.rebuild_rows(cx);
        }
        window.focus(&self.focus, cx);
    }

    fn tree_current(&self, index: usize, key: &Key, cx: &App) -> bool {
        self.view == View::Projects
            && self
                .navigator
                .visible
                .get(index)
                .is_some_and(|row| row.key == *key)
            && navigation_roots(self.store.read(cx)).any(|root| root.directory == key.0.directory)
    }

    fn tree_click(
        &mut self,
        index: usize,
        key: &Key,
        confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tree_current(index, key, cx) || self.busy(cx) {
            return;
        }
        let Key(target, kind) = key;
        if self
            .store
            .read(cx)
            .get(&target.directory)
            .is_none_or(|project| project.status == MavenStatus::Restricted)
        {
            return;
        }
        let branch = self
            .navigator
            .visible
            .get(index)
            .is_some_and(|row| row.branch);
        self.select_tree_target(target, window, cx);
        self.navigator.cursor = Some(index);
        if let Kind::Dependency(path) = kind
            && confirm
            && self.current(cx).is_some_and(|project| !project.stale)
        {
            self.analyze_path(path, window, cx);
        } else if branch {
            if !self.navigator.expanded.remove(key) {
                self.navigator.expanded.insert(key.clone());
            }
            self.navigator.rebuild(self.store.read(cx));
        } else if matches!(kind, Kind::Import) {
            self.sync(window, cx);
        } else if self.can_execute(cx) {
            let fresh = self
                .current(cx)
                .is_some_and(|project| !project.stale && project.model.is_some());
            match kind {
                Kind::Goal(goal) if fresh => {
                    self.navigator.input = true;
                    if let Some(goals) = &self.goals {
                        goals.update(cx, |editor, cx| editor.set_text(goal.clone(), window, cx));
                    }
                    if confirm {
                        self.run(cx);
                    }
                }
                Kind::Describe(plugin) if fresh => {
                    self.store.update(cx, |store, cx| {
                        store.describe_plugin(&target.directory, plugin, cx)
                    });
                }
                Kind::Profile(id) if confirm => {
                    let current = self
                        .current(cx)
                        .and_then(|project| project.profiles.get(id).copied())
                        .unwrap_or_else(|| {
                            self.navigator
                                .visible
                                .get(index)
                                .and_then(|row| row.profile)
                                == Some(ToggleState::Selected)
                        });
                    self.set_profile(id, Some(!current), cx);
                }
                _ => {}
            }
        }
        cx.notify();
    }

    pub(super) fn tree_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let rows = &self.navigator.visible;
        if rows.is_empty() {
            return false;
        }
        let index = self.navigator.cursor.unwrap_or_default();
        let Some(node) = rows.get(index) else {
            return false;
        };
        let expanded = self.navigator.expanded.contains(&node.key);
        let next = match key {
            "up" => index.saturating_sub(1),
            "down" if self.navigator.cursor.is_none() => 0,
            "down" => (index + 1).min(rows.len().saturating_sub(1)),
            "home" => 0,
            "end" => rows.len().saturating_sub(1),
            "left" if !expanded => rows
                .iter()
                .take(index)
                .rposition(|row| row.depth < node.depth)
                .unwrap_or(index),
            "right" if expanded => rows
                .get(index + 1)
                .filter(|child| child.depth > node.depth)
                .map_or(index, |_| index + 1),
            "right" if !node.branch => return true,
            "enter" | "space" | "left" | "right" => {
                let selected = node.key.clone();
                let confirm = key == "enter" || matches!(selected.1, Kind::Profile(_));
                self.tree_click(index, &selected, confirm, window, cx);
                return true;
            }
            _ => return false,
        };
        if !self.busy(cx)
            && let Some(next_row) = rows.get(next)
        {
            let target = next_row.key.0.clone();
            self.select_tree_target(&target, window, cx);
        }
        self.navigator.cursor = Some(next);
        self.navigator
            .scroll
            .scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
        true
    }

    fn tree_row(&self, index: usize, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.navigator.visible.get(index)?;
        let key = row.key.clone();
        let Key(target, kind) = &key;
        let reactor = self.store.read(cx).get(&target.directory)?;
        let blocked = self.busy(cx) || reactor.status == MavenStatus::Restricted;
        let selected = self.navigator.cursor == Some(index);
        let expanded = self.navigator.expanded.contains(&key);
        let is_project = matches!(kind, Kind::Project);
        let enabled =
            !blocked && !(reactor.stale && matches!(kind, Kind::Goal(_) | Kind::Describe(_)));
        let scope = target
            .module
            .as_deref()
            .unwrap_or_else(|| ui::t("Entire reactor"));
        let tooltip = if matches!(kind, Kind::Goal(_)) {
            if reactor.stale {
                ui::t("Sync before running a goal").to_owned()
            } else {
                format!(
                    "{} · {scope}\n{}",
                    row.detail,
                    ui::t("Double-click or press Enter to run")
                )
            }
        } else if row.detail.is_empty() {
            row.label.clone()
        } else {
            row.detail.clone()
        };
        let mut item = ListItem::new(("maven-node", index))
            .height(rems_from_px(24_f32))
            .aria_role(gpui::Role::Button)
            .inset(true)
            .disabled(!enabled)
            .aria_label(row.label.clone())
            .tooltip(Tooltip::text(tooltip))
            .toggle_state(selected)
            .when(selected && self.focus.is_focused(window), |item| {
                item.aria_active_descendant()
            });
        if row.branch {
            let key = key.clone();
            item = item
                .toggle(expanded)
                .always_show_disclosure_icon(true)
                .on_toggle(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.tree_click(index, &key, false, window, cx)
                }));
        }
        if let Kind::Profile(id) = kind {
            let requested = reactor.profiles.get(id).copied();
            let state = requested
                .map(ToggleState::from)
                .or(row.profile)
                .unwrap_or_default();
            let toggle = key.clone();
            item = item
                .aria_role(gpui::Role::CheckBox)
                .aria_checked(state == ToggleState::Selected)
                .start_slot(
                    Checkbox::new(("maven-tree-profile", index), state)
                        .disabled(blocked)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.tree_click(index, &toggle, true, window, cx);
                        })),
                );
            if requested.is_some() {
                let reset = key.clone();
                let id = id.clone();
                item = item.end_slot(
                    IconButton::new(("maven-tree-reset", index), IconName::RotateCcw)
                        .disabled(blocked)
                        .aria_label(ui::t("Reset profile override"))
                        .tooltip(Tooltip::text(ui::t("Reset profile override")))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            if this.tree_current(index, &reset, cx) && !this.busy(cx) {
                                this.select_tree_target(&reset.0, window, cx);
                                this.set_profile(&id, None, cx);
                            }
                        })),
                );
            }
        } else {
            item = item.start_slot(
                Icon::new(if row.icon == IconName::Folder && expanded {
                    IconName::FolderOpen
                } else {
                    row.icon
                })
                .size(IconSize::Small)
                .color(if is_project {
                    Color::Accent
                } else {
                    Color::Muted
                }),
            );
        }
        let label = row.label.clone();
        let context_key = key.clone();
        let owner = cx.weak_entity();
        let item = div()
            .w_full()
            .pl(rems_from_px(16. * (1 + row.depth.min(9)) as f32))
            .debug_selector(|| format!("maven-tree-{index}"))
            .child(
                item.child(
                    Label::new(label)
                        .when_else(
                            matches!(
                                kind,
                                Kind::Dependency(_)
                                    | Kind::Plugin(_)
                                    | Kind::SavedDependency(..)
                                    | Kind::SavedSource(..)
                            ),
                            |label| label.size(LabelSize::Small).truncate_middle(),
                            |label| label.truncate(),
                        )
                        .when(is_project, |label| label.weight(gpui::FontWeight::SEMIBOLD))
                        .when(matches!(kind, Kind::Empty), |label| {
                            label.color(Color::Muted)
                        }),
                )
                .on_click(cx.listener(
                    move |this, event: &gpui::ClickEvent, window, cx| {
                        let double =
                            event.click_count() == 2 && this.navigator.cursor == Some(index);
                        if event.click_count() == 1
                            || (double && matches!(key.1, Kind::Goal(_) | Kind::Dependency(_)))
                        {
                            this.tree_click(index, &key, double, window, cx);
                        }
                    },
                )),
            );
        if !enabled || (reactor.snapshot.is_some() && !is_project) {
            return Some(item.into_any_element());
        }
        Some(
            ui::right_click_menu(("maven-tree-context", index))
                .trigger(move |_, _, _| item)
                .maybe_menu(move |window, cx| {
                    let panel = owner.upgrade()?;
                    if !panel.read(cx).tree_current(index, &context_key, cx) {
                        return None;
                    }
                    let key = context_key.clone();
                    Some(ContextMenu::build(
                        window,
                        cx,
                        move |mut menu, window, cx| {
                            if matches!(key.1, Kind::Profiles) {
                                let store = panel.read(cx).store.clone();
                                let directory = key.0.directory;
                                let disabled = store
                                    .read(cx)
                                    .get(&directory)
                                    .is_none_or(|project| project.profiles.is_empty());
                                return menu.item(
                                    ui::ContextMenuEntry::new(ui::t("Reset Maven profiles"))
                                        .icon(IconName::RotateCcw)
                                        .disabled(disabled)
                                        .handler(move |_, cx| {
                                            store.update(cx, |store, cx| {
                                                store.reset_profiles(&directory, cx)
                                            });
                                        }),
                                );
                            }
                            if matches!(key.1, Kind::Project) {
                                let target = &key.0;
                                let store = panel.read(cx).store.read(cx);
                                let directory = match &target.module {
                                    None => Some(target.directory.as_path()),
                                    Some(module) => store
                                        .get(&target.directory)
                                        .and_then(|root| root.model.as_ref())
                                        .and_then(|model| {
                                            model
                                                .modules
                                                .iter()
                                                .find(|entry| module_id(entry) == *module)
                                        })
                                        .and_then(MavenModule::directory)
                                        .filter(|path| path.starts_with(&target.directory)),
                                };
                                if let Some(directory) = directory {
                                    let pom = directory.join("pom.xml");
                                    let ignored = store.excluded(directory);
                                    menu = menu_actions::pom_menu(menu, &pom, window, cx);
                                    if ignored {
                                        return menu;
                                    }
                                    menu = menu.separator();
                                }
                            }
                            let act = |view: Option<View>| {
                                let panel = panel.clone();
                                let key = key.clone();
                                move |window: &mut Window, cx: &mut App| {
                                    panel.update(cx, |this, cx| {
                                        if this.busy(cx) || !this.tree_current(index, &key, cx) {
                                            return;
                                        }
                                        this.select_tree_target(&key.0, window, cx);
                                        this.navigator.cursor = Some(index);
                                        if let Some(view) = view {
                                            this.show(view, cx);
                                        } else {
                                            this.open_pom(window, cx);
                                        }
                                    })
                                }
                            };
                            if let Kind::Dependency(path) = &key.1 {
                                let store = &panel.read(cx).store;
                                let disabled = store
                                    .read(cx)
                                    .get(&key.0.directory)
                                    .is_none_or(|root| root.stale || root.offline);
                                menu = menu_actions::downloads(
                                    menu,
                                    store,
                                    &key.0.directory,
                                    key.0.module.clone(),
                                    path.last().map(String::as_str),
                                    disabled,
                                )
                                .separator();
                            }
                            if matches!(key.1, Kind::Profile(_)) {
                                let panel = panel.clone();
                                let profile = key.clone();
                                menu = menu
                                    .entry(
                                        ui::t("Toggle Maven profile"),
                                        None,
                                        move |window, cx| {
                                            panel.update(cx, |this, cx| {
                                                this.tree_click(index, &profile, true, window, cx)
                                            });
                                        },
                                    )
                                    .separator();
                            }
                            if let Kind::Goal(goal) = &key.1 {
                                let panel = panel.clone();
                                let run_key = key.clone();
                                menu = menu
                                    .entry(
                                        format!("{} {goal}", ui::t("Run")),
                                        None,
                                        move |window, cx| {
                                            panel.update(cx, |this, cx| {
                                                this.tree_click(index, &run_key, true, window, cx)
                                            });
                                        },
                                    )
                                    .separator();
                            }
                            menu.entry(ui::t("Open Maven POM"), None, act(None))
                                .when(!matches!(key.1, Kind::Project), |menu| {
                                    menu.entry(
                                        View::EffectivePom.label(),
                                        None,
                                        act(Some(View::EffectivePom)),
                                    )
                                })
                                .entry(
                                    View::Dependencies.label(),
                                    None,
                                    act(Some(View::Dependencies)),
                                )
                                .entry(View::Analyzer.label(), None, act(Some(View::Analyzer)))
                        },
                    ))
                })
                .into_any_element(),
        )
    }

    fn open_pom(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let Some(project) = self.current(cx) else {
            return;
        };
        let directory = if self.module.is_none() {
            Some(project.directory.as_path())
        } else {
            project
                .model
                .as_deref()
                .and_then(|model| self.selected_module(model))
                .and_then(MavenModule::directory)
        };
        let Some(directory) =
            directory.filter(|directory| directory.starts_with(&project.directory))
        else {
            return;
        };
        let owner = workspace.read(cx).project().read(cx);
        let Some(path) = owner
            .find_project_path(directory.join("pom.xml"), cx)
            .filter(|path| {
                owner
                    .entry_for_path(path, cx)
                    .is_some_and(|entry| entry.is_file())
            })
        else {
            return;
        };
        workspace
            .update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .detach_and_notify_err(workspace.downgrade(), window, cx);
    }

    fn set_projects_expanded(
        &mut self,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(cx) {
            return;
        }
        let store = self.store.read(cx);
        if expanded {
            for project in navigation_roots(store) {
                let target = Target {
                    directory: project.directory.clone(),
                    module: None,
                };
                self.navigator
                    .expanded
                    .insert(Key(target.clone(), Kind::Project));
                if let Some(data) = &project.snapshot {
                    for index in 0..data.snapshot.modules.len() {
                        self.navigator
                            .expanded
                            .insert(Key(target.clone(), Kind::SavedModule(index)));
                    }
                }
                let Some(model) = &project.model else {
                    continue;
                };
                let root = model.root_index(&project.directory);
                for (index, module) in model.modules.iter().enumerate() {
                    if Some(index) != root {
                        self.navigator.expanded.insert(Key(
                            Target {
                                module: Some(module_id(module)),
                                ..target.clone()
                            },
                            Kind::Project,
                        ));
                    }
                }
            }
        } else {
            self.navigator.expanded.clear();
            self.navigator.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        self.navigator.rebuild(store);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn generate_sources(&self, cx: &mut Context<Self>) {
        if self.can_execute(cx)
            && self.current(cx).is_some_and(|root| !root.stale)
            && let Some(directory) = &self.directory
        {
            self.store.update(cx, |store, cx| {
                store.run_action(
                    directory,
                    self.module.clone(),
                    project::maven::MavenAction::GenerateSources,
                    cx,
                )
            });
        }
    }

    pub(super) fn tree_view(&self, width: Pixels, window: &Window, cx: &Context<Self>) -> Div {
        let rem = window.rem_size();
        let stride = (DynamicSpacing::Base24.rems(cx) + rems(0.125)) * rem;
        let divider = rems(0.375) * rem + px(1.);
        let available = width - rems(0.75) * rem;
        let overflow = available < stride * 11. + divider * 3.;
        let narrow = available < stride * 9. + divider * 2.;
        let border = cx.theme().colors().border_variant;
        let current = self.current(cx);
        let selected_goal = self.navigator.cursor.and_then(|index| {
            let key = &self.navigator.visible.get(index)?.key;
            matches!(key.1, Kind::Goal(_)).then(|| (index, key.clone()))
        });
        let busy = self.busy(cx);
        let enabled = self.can_execute(cx);
        let can_sync = self.can_sync(cx);
        let offline = current.is_some_and(|project| project.offline);
        let ignored =
            current.is_some_and(|project| self.store.read(cx).excluded(&project.directory));
        let override_tests = current.and_then(MavenProject::project_skip_tests);
        let skip_tests = override_tests
            .or(self.store.read(cx).settings().skip_tests)
            .unwrap_or(false);
        let restricted = current.is_some_and(|project| project.status == MavenStatus::Restricted);
        let icon = |id: &'static str, icon, label: &'static str| {
            IconButton::toolbar(id, icon, label).icon_color(Color::Muted)
        };
        let panel = cx.weak_entity();
        let header = ui::tool_window_header(ui::t("Maven"), cx)
            .debug_selector(|| "maven-sidebar-header".into())
            .child(
                Label::new("Maven")
                    .weight(gpui::FontWeight::SEMIBOLD)
                    .flex_1(),
            )
            .child(
                icon(
                    "maven-tree-lifecycle",
                    IconName::ListTodo,
                    View::Lifecycle.label(),
                )
                .disabled(!enabled)
                .on_click(cx.listener(|this, _, _, cx| this.show(View::Lifecycle, cx))),
            )
            .child(
                icon(
                    "maven-tree-settings",
                    IconName::Settings,
                    ui::t("Maven settings"),
                )
                .on_click(|_, window, cx| open_settings(window, cx)),
            )
            .child(
                PopoverMenu::new("maven-tree-menu")
                    .trigger_with_tooltip(
                        icon("maven-tree-views", IconName::Ellipsis, ui::t("Maven views")),
                        Tooltip::text(ui::t("Maven views")),
                    )
                    .anchor(gpui::Anchor::TopRight)
                    .menu(move |window, cx| {
                        let panel = panel.upgrade()?;
                        Some(ContextMenu::build(window, cx, |mut menu, window, cx| {
                            let open = panel.clone();
                            menu = menu_actions::project_links(menu, panel.read(cx), window, cx);
                            menu = menu
                                .item(
                                    ui::ContextMenuEntry::new(ui::t("Open Maven POM"))
                                        .icon(IconName::FileCode)
                                        .disabled(panel.read(cx).current(cx).is_none_or(
                                            |project| project.status == MavenStatus::Restricted,
                                        ))
                                        .handler(move |window, cx| {
                                            open.update(cx, |this, cx| this.open_pom(window, cx))
                                        }),
                                )
                                .separator();
                            for view in View::TABS {
                                let panel = panel.clone();
                                menu = menu.item(
                                    ui::ContextMenuEntry::new(view.label())
                                        .icon(view.icon())
                                        .handler(move |window, cx| {
                                            panel.update(cx, |this, cx| {
                                                this.show(view, cx);
                                                window.focus(&this.focus, cx);
                                            });
                                        }),
                                );
                            }
                            menu
                        }))
                    }),
            )
            .child(
                icon("maven-hide", IconName::Dash, ui::t("Hide Tool Window"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
            );
        let separator = || div().h_4().w_px().mx_0p5().bg(border);
        let tools = h_flex()
            .id("maven-tree-tools")
            .role(gpui::Role::Toolbar)
            .aria_label(ui::t("Maven projects"))
            .tab_group()
            .w_full()
            .px_1p5()
            .h(ui::Tab::container_height(cx))
            .flex_none()
            .gap_0p5()
            .border_b_1()
            .border_color(border)
            .child(
                icon(
                    "maven-tree-sync",
                    IconName::RotateCw,
                    ui::t("Sync Maven projects"),
                )
                .disabled(!can_sync)
                .on_click(cx.listener(|this, _, window, cx| this.sync(window, cx))),
            )
            .child(
                PopoverMenu::new("maven-sync-options")
                    .trigger_with_tooltip(
                        icon(
                            "maven-sync-choose",
                            IconName::ChevronDown,
                            ui::t("Sync options"),
                        )
                        .icon_size(IconSize::XSmall)
                        .disabled(busy),
                        Tooltip::text(ui::t("Sync options")),
                    )
                    .menu({
                        let store = self.store.clone();
                        move |window, cx| {
                            let changed = store.clone();
                            let all = store.clone();
                            Some(ContextMenu::build(window, cx, |menu, _, _| {
                                menu.entry(
                                    ui::t("Sync changed Maven projects"),
                                    None,
                                    move |_, cx| {
                                        changed.update(cx, |store, cx| store.sync_all(true, cx))
                                    },
                                )
                                .entry(ui::t("Reload all Maven projects"), None, move |_, cx| {
                                    all.update(cx, |store, cx| store.sync_all(false, cx))
                                })
                                .separator()
                                .entry(
                                    ui::t("Maven settings"),
                                    None,
                                    open_settings,
                                )
                            }))
                        }
                    }),
            )
            .when(!narrow, |tools| {
                tools
                    .child(
                        icon(
                            "maven-generate",
                            IconName::MavenLifecycle,
                            ui::t("Generate sources and update folders"),
                        )
                        .disabled(!enabled || current.is_some_and(|project| project.stale))
                        .on_click(cx.listener(|this, _, _, cx| this.generate_sources(cx))),
                    )
                    .child(
                        PopoverMenu::new("maven-download-menu")
                            .trigger_with_tooltip(
                                icon(
                                    "maven-download",
                                    IconName::Download,
                                    ui::t("Download sources and documentation"),
                                )
                                .disabled(
                                    !enabled
                                        || offline
                                        || current.is_some_and(|project| project.stale),
                                ),
                                Tooltip::text(ui::t("Download sources and documentation")),
                            )
                            .menu({
                                let owner = cx.weak_entity();
                                move |window, cx| {
                                    let panel = owner.upgrade()?;
                                    let panel = panel.read(cx);
                                    let directory = panel.directory.clone()?;
                                    let store = panel.store.clone();
                                    let module = panel.module.clone();
                                    Some(ContextMenu::build(window, cx, |menu, _, _| {
                                        menu_actions::downloads(
                                            menu, &store, &directory, module, None, false,
                                        )
                                    }))
                                }
                            }),
                    )
                    .child(separator())
            })
            .child(
                icon(
                    "maven-tree-run",
                    IconName::PlayOutlined,
                    ui::t("Run selected Maven goal"),
                )
                .disabled(
                    !enabled
                        || current.is_some_and(|project| project.stale)
                        || selected_goal.is_none(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some((index, key)) = &selected_goal {
                        this.tree_click(*index, key, true, window, cx);
                    }
                })),
            )
            .child(
                icon(
                    "maven-tree-offline",
                    IconName::Disconnected,
                    ui::t("Toggle Maven offline mode and sync"),
                )
                .toggle_state(offline)
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.can_execute(cx)
                        && let Some(directory) = &this.directory
                    {
                        this.store
                            .update(cx, |store, cx| store.set_offline(directory, !offline, cx));
                    }
                })),
            )
            .child(
                icon("maven-skip-tests", IconName::Slash, ui::t("Skip tests"))
                    .toggle_state(skip_tests)
                    .disabled(busy || override_tests.is_some())
                    .when(override_tests.is_some(), |button| {
                        button.tooltip(Tooltip::text(ui::t("Set in Maven project settings")))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(app) = this.app_state.upgrade() {
                            settings::update_settings_file(
                                app.fs.clone(),
                                cx,
                                move |settings, _| {
                                    settings.project.maven.get_or_insert_default().skip_tests =
                                        Some(!skip_tests);
                                },
                            );
                        }
                    })),
            )
            .when(!narrow, |tools| tools.child(separator()))
            .child(
                icon(
                    "maven-tree-command",
                    IconName::Terminal,
                    ui::t("Run Maven goal"),
                )
                .disabled(!enabled)
                .toggle_state(self.navigator.input)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.navigator.input = !this.navigator.input;
                    if this.navigator.input
                        && let Some(editor) = &this.goals
                    {
                        window.focus(&editor.focus_handle(cx), cx);
                    } else {
                        window.focus(&this.focus, cx);
                    }
                    cx.notify();
                })),
            )
            .when(!overflow, |tools| {
                tools
                    .child(
                        icon(
                            "maven-tree-analyzer",
                            IconName::GitGraph,
                            View::Analyzer.label(),
                        )
                        .disabled(
                            current.is_none_or(|project| project.stale || project.model.is_none()),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.show(View::Analyzer, cx))),
                    )
                    .child(separator())
                    .child(
                        icon(
                            "maven-tree-expand",
                            IconName::ChevronUpDown,
                            ui::t("Expand projects"),
                        )
                        .disabled(busy || current.is_none())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_projects_expanded(true, window, cx)
                        })),
                    )
                    .child(
                        icon(
                            "maven-tree-collapse",
                            IconName::ListCollapse,
                            ui::t("Collapse All"),
                        )
                        .disabled(self.navigator.expanded.is_empty() || busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_projects_expanded(false, window, cx)
                        })),
                    )
            })
            .when(overflow, |tools| {
                let owner = cx.weak_entity();
                tools.child(
                    div()
                        .debug_selector(|| "maven-more-actions".into())
                        .flex_none()
                        .child(
                            PopoverMenu::new("maven-overflow")
                                .trigger(icon(
                                    "maven-more",
                                    IconName::ChevronDown,
                                    ui::t("More actions"),
                                ))
                                .anchor(gpui::Anchor::TopRight)
                                .menu(move |window, cx| {
                                    let panel = owner.upgrade()?;
                                    Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                                        let state = panel.read(cx);
                                        let current = state.current(cx);
                                        if narrow {
                                            let target = state.directory.clone();
                                            let module = state.module.clone();
                                            let generate = panel.clone();
                                            let disabled = !state.can_execute(cx)
                                                || current.is_none_or(|project| project.stale);
                                            menu = menu.item(
                                                ui::ContextMenuEntry::new(ui::t(
                                                    "Generate sources and update folders",
                                                ))
                                                .icon(IconName::MavenLifecycle)
                                                .disabled(disabled)
                                                .handler(move |_, cx| {
                                                    generate.update(cx, |panel, cx| {
                                                        if panel.directory == target
                                                            && panel.module == module
                                                        {
                                                            panel.generate_sources(cx);
                                                        }
                                                    })
                                                }),
                                            );
                                            if let Some(directory) = &state.directory {
                                                menu = menu_actions::downloads(
                                                    menu,
                                                    &state.store,
                                                    directory,
                                                    state.module.clone(),
                                                    None,
                                                    disabled
                                                        || current
                                                            .is_none_or(|project| project.offline),
                                                );
                                            }
                                            menu = menu.separator();
                                        }
                                        let analyzer = panel.clone();
                                        menu = menu
                                            .item(
                                                ui::ContextMenuEntry::new(View::Analyzer.label())
                                                    .icon(IconName::GitGraph)
                                                    .disabled(current.is_none_or(|project| {
                                                        project.stale || project.model.is_none()
                                                    }))
                                                    .handler(move |_, cx| {
                                                        analyzer.update(cx, |panel, cx| {
                                                            panel.show(View::Analyzer, cx)
                                                        })
                                                    }),
                                            )
                                            .separator();
                                        for (label, icon, expand) in [
                                            (
                                                ui::t("Expand projects"),
                                                IconName::ChevronUpDown,
                                                true,
                                            ),
                                            (ui::t("Collapse All"), IconName::ListCollapse, false),
                                        ] {
                                            let owner = panel.clone();
                                            menu = menu.item(
                                                ui::ContextMenuEntry::new(label)
                                                    .icon(icon)
                                                    .disabled(
                                                        state.busy(cx)
                                                            || if expand {
                                                                current.is_none()
                                                            } else {
                                                                state.navigator.expanded.is_empty()
                                                            },
                                                    )
                                                    .handler(move |window, cx| {
                                                        owner.update(cx, |panel, cx| {
                                                            panel.set_projects_expanded(
                                                                expand, window, cx,
                                                            )
                                                        })
                                                    }),
                                            );
                                        }
                                        menu
                                    }))
                                }),
                        ),
                )
            });
        let body = uniform_list(
            "maven-navigation",
            self.navigator.visible.len(),
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                range
                    .filter_map(|index| this.tree_row(index, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.navigator.scroll)
        .size_full();
        v_flex()
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(header)
            .child(tools)
            .child(
                div()
                    .id("maven-tree-region")
                    .role(gpui::Role::Group)
                    .aria_label(ui::t("Maven tree"))
                    .debug_selector(|| "maven-project-tree".into())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .py_1()
                    .child(body),
            )
            .when_some(current, |panel, project| {
                panel
                    .when(
                        !busy && !ignored && (project.model.is_none() || project.stale),
                        |panel| {
                            if restricted {
                                panel.child(
                                    div().px_2().py_1().child(
                                        Label::new(ui::t(
                                            "Trust this project to import or run Maven goals",
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    ),
                                )
                            } else {
                                panel.child(
                                    div().px_2().py_1().child(
                                        self.import_button("maven-tree-import", cx)
                                            .label_size(LabelSize::Small),
                                    ),
                                )
                            }
                        },
                    )
                    .when((self.navigator.input && enabled) || busy, |panel| {
                        let scope = self
                            .module
                            .clone()
                            .unwrap_or_else(|| ui::t("Entire reactor").into());
                        panel.child(
                            v_flex()
                                .w_full()
                                .flex_none()
                                .py_1()
                                .gap_1()
                                .border_t_1()
                                .border_color(border)
                                .child(
                                    div().px_2().child(
                                        Label::new(scope)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    ),
                                )
                                .child(self.goals_bar(true, cx)),
                        )
                    })
                    .child(self.status(project, true, cx))
            })
            .when(current.is_none(), |panel| {
                panel.child(
                    div().px_2().py_1().child(
                        Label::new(if self.store.read(cx).enabled() {
                            ui::t("Open a local project containing pom.xml")
                        } else {
                            ui::t("Maven is unavailable in this workspace")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maven_panel::tests::{dependency, module};
    use project::maven::MavenProfile;

    fn fixture(root: &Path) -> MavenModel {
        let make = |name: &str, folder: &str, children: Vec<String>| {
            let mut entry = module();
            entry.artifact_id = name.into();
            entry.modules = children;
            entry.output_directory = Some(root.join(folder).join("target/classes"));
            entry
        };
        MavenModel {
            modules: vec![
                make("web-service", "services/http", vec![]),
                make("service-group", "services", vec!["http/pom.xml".into()]),
                make("orders", "", vec!["services".into()]),
            ],
            profiles: [true, false]
                .into_iter()
                .map(|active| MavenProfile {
                    id: "local".into(),
                    source: "pom".into(),
                    active,
                    module: Some(
                        if active {
                            "org.example:orders:1"
                        } else {
                            "org.example:web-service:1"
                        }
                        .into(),
                    ),
                })
                .collect(),
            graph: None,
        }
    }

    #[test]
    fn tree_uses_aggregation_not_inheritance_and_restores_each_modules_goals() {
        let path = Path::new(util::path!("/orders"));
        let mut model = fixture(path);
        let mut tree = Navigator::default();
        let root = Target {
            directory: path.to_owned(),
            module: None,
        };
        let services = Target {
            module: Some("org.example:service-group".into()),
            ..root.clone()
        };
        let web = Target {
            module: Some("org.example:web-service".into()),
            ..root.clone()
        };
        tree.expanded.extend([
            Key(root, Kind::Profiles),
            Key(services.clone(), Kind::Project),
            Key(web.clone(), Kind::Project),
            Key(web.clone(), Kind::Lifecycle),
            Key(web.clone(), Kind::Plugins),
            Key(
                web.clone(),
                Kind::Plugin("org.example:foo-maven-plugin:3".into()),
            ),
            Key(web.clone(), Kind::Repositories),
        ]);
        for _ in 0..2 {
            tree.visible.clear();
            tree.reactor(path, Some(&model), false, None);
            let projects = tree
                .visible
                .iter()
                .filter(|node| node.key.1 == Kind::Project)
                .map(|node| (node.label.as_str(), node.depth))
                .collect::<Vec<_>>();
            assert_eq!(
                projects,
                [("orders", 0), ("service-group", 1), ("web-service", 2)]
            );
            assert_eq!(
                tree.visible
                    .iter()
                    .filter_map(|row| row.profile)
                    .collect::<Vec<_>>(),
                [ToggleState::Indeterminate]
            );
            for goal in [
                "validate",
                "test",
                "deploy",
                "org.example:foo-maven-plugin:3:check",
            ] {
                let matching = tree
                    .visible
                    .iter()
                    .filter(|node| node.key.1 == Kind::Goal(goal.into()))
                    .map(|node| &node.key.0)
                    .collect::<Vec<_>>();
                assert_eq!(matching, [&web]);
            }
            assert!(
                tree.visible
                    .iter()
                    .any(|node| node.key == Key(web.clone(), Kind::Repository("central".into())))
            );
            model.modules.reverse();
        }
        tree.expanded.remove(&Key(services, Kind::Project));
        tree.visible.clear();
        tree.reactor(path, Some(&model), false, None);
        assert!(tree.visible.iter().all(|row| row.key.0 != web));
    }

    #[test]
    fn dependency_tree_is_lazy_and_keyed_by_the_resolved_path() {
        let root = Path::new(util::path!("/example"));
        let mut module = module();
        let mut left = dependency("left");
        left.children = (0..5000)
            .map(|n| dependency(&format!("child-{n}")))
            .collect();
        let mut right = dependency("right");
        right.children.push(dependency("child-0"));
        module.tree = vec![left, right];
        let model = MavenModel {
            modules: vec![module],
            profiles: vec![],
            graph: None,
        };
        let target = Target {
            directory: root.to_owned(),
            module: None,
        };
        let mut tree = Navigator::default();
        tree.expanded.extend([
            Key(target.clone(), Kind::Dependencies),
            Key(target, Kind::Dependency(vec!["org.example:right:1".into()])),
        ]);
        tree.reactor(root, Some(&model), false, None);
        let nodes = tree
            .visible
            .iter()
            .filter_map(|node| match &node.key.1 {
                Kind::Dependency(path) => Some(path),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(nodes.len(), 3);
        assert!(
            nodes
                .iter()
                .any(|path| path.as_slice() == ["org.example:right:1", "org.example:child-0:1"])
        );
        assert!(
            !tree
                .visible
                .iter()
                .any(|row| row.label.contains("org.example:api:1"))
        );
        tree.reactor(Path::new(util::path!("/other")), None, true, None);
        assert!(matches!(tree.visible.last(),Some(row) if row.key.1==Kind::Project));
    }

    #[test]
    fn saved_maven_tree_has_no_executable_module_or_analysis_targets() {
        use project::build_snapshot::{BuildSnapshot, Dependency, Module, Source};
        let root = Path::new(util::path!("/sample"));
        let target = Target {
            directory: root.to_owned(),
            module: None,
        };
        let data = BuildSnapshot {
            imported: std::time::SystemTime::now(),
            modules: vec![
                Module {
                    name: "api".into(),
                    id: "org.example:api:1".into(),
                    build: "Maven".into(),
                    directory: "api".into(),
                    sources: vec![Source {
                        directory: "api/src/test/java".into(),
                        name: "test".into(),
                        test: true,
                        resource: false,
                    }],
                    dependencies: vec![
                        Dependency {
                            requested: "org.example:tool:2".into(),
                            selected: None,
                            scope: "test".into(),
                            depth: Some(0),
                        },
                        Dependency {
                            requested: "org.example:child:1".into(),
                            selected: None,
                            scope: "test".into(),
                            depth: Some(1),
                        },
                    ],
                },
                Module {
                    name: "root".into(),
                    id: "org.example:root:1".into(),
                    build: "Maven".into(),
                    directory: PathBuf::new(),
                    sources: Vec::new(),
                    dependencies: Vec::new(),
                },
            ],
        };
        let mut tree = Navigator::default();
        tree.expanded.extend(
            [
                Kind::SavedModule(0),
                Kind::SavedSources(0),
                Kind::SavedDependencies(0),
            ]
            .into_iter()
            .map(|kind| Key(target.clone(), kind)),
        );
        tree.restored(root, Path::new(""), &data);
        assert_eq!(
            tree.visible.first().map(|node| node.label.as_str()),
            Some("root")
        );
        assert_eq!(tree.visible.len(), 6);
        assert!(tree.visible.iter().all(|row| row.key.0 == target
            && matches!(
                row.key.1,
                Kind::Project
                    | Kind::SavedModule(0)
                    | Kind::SavedSources(0)
                    | Kind::SavedSource(0, 0)
                    | Kind::SavedDependencies(0)
                    | Kind::SavedDependency(0, 0)
            )));
        assert!(
            tree.visible
                .iter()
                .any(|row| row.label == "tool:2  [test]"
                    && row.detail.contains("org.example:tool:2"))
        );
        assert!(
            tree.visible
                .iter()
                .any(|row| row.label == Path::new("src/test/java").display().to_string())
        );
        tree.visible.clear();
        tree.expanded
            .insert(Key(target, Kind::SavedDependency(0, 0)));
        tree.restored(root, Path::new(""), &data);
        let child = tree.visible.last().expect("Nested artifact");
        assert!(child.label.starts_with("child:1") && child.depth == 4);
    }
}
