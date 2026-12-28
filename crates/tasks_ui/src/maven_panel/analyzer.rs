use super::*;
use gpui::Task;
use project::maven::{
    archive::{self, Artifact, EntryKind, Origin, UsageRisk},
    graph::{MavenDependencyGraph, MavenNode, MavenNodeId, MavenResolution},
    usage::{BytecodeUsage, UsageReport},
};
use std::time::Duration;

const PAGE: usize = 48;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Filter {
    #[default]
    Tree,
    Conflicts,
    Usage(BytecodeUsage),
}

impl Filter {
    fn title(self) -> &'static str {
        match self {
            Self::Tree => ui::t("Dependency tree"),
            Self::Conflicts => ui::t("Conflicts"),
            Self::Usage(usage) => usage_title(usage),
        }
    }
}

fn usage_title(usage: BytecodeUsage) -> &'static str {
    match usage {
        BytecodeUsage::Used => ui::t("Used in bytecode"),
        BytecodeUsage::Undeclared => ui::t("Used but undeclared"),
        BytecodeUsage::PossiblyUnused => ui::t("Possibly unused"),
        BytecodeUsage::TestOnly => ui::t("Only used by tests"),
    }
}

fn resolution(node: &MavenNode) -> String {
    match &node.resolution {
        MavenResolution::Selected if node.depth == 0 => ui::t("Module").into(),
        MavenResolution::Selected if node.depth == 1 => ui::t("Direct dependency").into(),
        MavenResolution::Selected => ui::t("Transitive dependency").into(),
        MavenResolution::Duplicate => ui::t("Omitted duplicate").into(),
        MavenResolution::Conflict(version) => format!("{} → {version}", ui::t("Conflict")),
        MavenResolution::Cycle => ui::t("Cycle").into(),
        MavenResolution::Omitted => ui::t("Omitted").into(),
        MavenResolution::Unknown => ui::t("Unverified path").into(),
    }
}

fn origin_names(origins: &[Origin]) -> String {
    if origins.is_empty() {
        return ui::t("Unknown").into();
    }
    origins
        .iter()
        .map(|origin| match origin {
            Origin::Central => ui::t("Maven Central (repository ID)"),
            Origin::Other(name) => name.as_str(),
            Origin::Local => ui::t("Local install"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Default)]
struct Tree {
    expanded: BTreeSet<MavenNodeId>,
    visible: Vec<MavenNodeId>,
    module: Option<usize>,
    filter: Filter,
    query: String,
}

impl Tree {
    fn query_changed(&self, text: &str) -> bool {
        !text.trim().eq_ignore_ascii_case(&self.query)
    }

    fn reveal(&mut self, graph: &MavenDependencyGraph, modules: usize, id: MavenNodeId) {
        self.query.clear();
        self.filter = Filter::Tree;
        self.expanded.extend(graph.path(id));
        self.rebuild(graph, modules);
    }

    fn flat(&self) -> bool {
        self.filter != Filter::Tree || !self.query.is_empty()
    }

    fn rebuild(&mut self, graph: &MavenDependencyGraph, modules: usize) {
        self.visible.clear();
        for module in self.module.map_or(0..modules, |index| index..index + 1) {
            if let Some(root) = graph.root(module) {
                self.append(graph, root);
            }
        }
    }

    fn append(&mut self, graph: &MavenDependencyGraph, id: MavenNodeId) {
        self.visible.push(id);
        if self.expanded.contains(&id)
            && let Some(node) = graph.node(id)
        {
            for child in &node.children {
                self.append(graph, *child);
            }
        }
    }

    fn search(
        graph: &MavenDependencyGraph,
        usage: Option<&UsageReport>,
        module: Option<usize>,
        filter: Filter,
        query: &str,
    ) -> Vec<MavenNodeId> {
        graph
            .iter(module)
            .filter_map(|(id, node)| {
                let matches = match filter {
                    Filter::Tree => true,
                    Filter::Conflicts => matches!(node.resolution, MavenResolution::Conflict(_)),
                    Filter::Usage(kind) => {
                        node.depth > 0
                            && node.resolution == MavenResolution::Selected
                            && usage
                                .and_then(|report| report.get(node.module, &node.coordinate))
                                .is_some_and(|finding| {
                                    finding.usage == kind
                                        || kind == BytecodeUsage::TestOnly && finding.test_only
                                })
                    }
                };
                (matches
                    && (query.is_empty()
                        || node.coordinate.to_ascii_lowercase().contains(query)
                        || node.scope.contains(query)))
                .then_some(id)
            })
            .collect()
    }
}

#[derive(Clone)]
enum Link {
    Node(MavenNodeId),
    Pom(String, Option<u32>),
    CachedPom,
    ShowPaths,
    Inspect,
    Source(String),
    Class(String),
    References(String),
    Package(String),
    Page(usize),
    Children(usize),
    Paths(usize),
}

struct Detail {
    title: String,
    value: String,
    link: Option<Link>,
    warning: bool,
}

impl Detail {
    fn new(title: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            value: value.into(),
            link: None,
            warning: false,
        }
    }
    fn link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }
    fn warn(mut self) -> Self {
        self.warning = true;
        self
    }
    fn pom(title: &str, coordinate: &str, line: Option<u32>) -> Self {
        Self::new(
            title,
            match line {
                Some(number) => format!("{coordinate} · {number}"),
                None => coordinate.to_owned(),
            },
        )
        .link(Link::Pom(coordinate.to_owned(), line))
    }
}

struct Document {
    title: String,
    lines: Vec<String>,
    highlight: Option<usize>,
}

impl Document {
    fn new(title: String, text: String, line: Option<u32>) -> Self {
        let lines = text.lines().map(str::to_owned).collect::<Vec<_>>();
        let highlight = line
            .and_then(|line| line.checked_sub(1))
            .map(|line| line as usize)
            .filter(|line| *line < lines.len());
        Self {
            title,
            lines,
            highlight,
        }
    }
}

enum Loaded {
    Artifact(Artifact),
    Document(Document),
}

#[derive(Default)]
pub(super) struct State {
    tree: Tree,
    selected: Option<MavenNodeId>,
    search: Option<Entity<Editor>>,
    entries: Option<Entity<Editor>>,
    filtering: Option<Task<()>>,
    loading: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    paths: usize,
    paths_open: bool,
    children: usize,
    page: usize,
    artifact: Option<Artifact>,
    kind: Option<EntryKind>,
    class: Option<String>,
    document: Option<Document>,
    error: Option<&'static str>,
    usage: Option<Weak<UsageReport>>,
}

impl State {
    pub(super) fn clear_selection(&mut self) {
        self.loading = None;
        self.filtering = None;
        self.selected = None;
        self.artifact = None;
        self.kind = None;
        self.page = 0;
        self.paths = 0;
        self.paths_open = false;
        self.children = 0;
        self.class = None;
        self.document = None;
        self.error = None;
        self.scroll = UniformListScrollHandle::new();
    }

    pub(super) fn reset(&mut self) {
        self.clear_selection();
        self.tree = Tree::default();
        self.usage = None;
    }

    fn select(&mut self, id: Option<MavenNodeId>) {
        if self.selected != id {
            self.clear_selection();
            self.selected = id;
        }
    }

    fn usage_changed(&self, project: Option<&MavenProject>) -> bool {
        match (
            &self.usage,
            project.and_then(|project| project.usage.as_ref()),
        ) {
            (Some(previous), Some(current)) => !previous.ptr_eq(&Arc::downgrade(current)),
            (None, None) => false,
            _ => true,
        }
    }
}

impl MavenPanel {
    pub(super) fn init_analyzer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.analyzer.search.is_some() {
            return;
        }
        let mut input = |placeholder: &'static str| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(placeholder, window, cx);
                editor
            })
        };
        let search = input(ui::t("Filter by coordinate or scope"));
        let entries = input(ui::t("Filter archive entries"));
        cx.subscribe(&search, |this, input, event, cx| {
            // Revealing a path also clears the editor. The queued edit must not
            // replace the winner we just selected with the first module root.
            if matches!(event, EditorEvent::BufferEdited)
                && this.view == View::Analyzer
                && this.analyzer.tree.query_changed(&input.read(cx).text(cx))
            {
                this.filter_dependencies(cx);
            }
        })
        .detach();
        cx.subscribe(&entries, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.analyzer.page = 0;
                this.analyzer.class = None;
                if this.analyzer.kind.is_some() {
                    this.analyzer.loading = None;
                }
                this.analyzer.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
        })
        .detach();
        self.analyzer.search = Some(search);
        self.analyzer.entries = Some(entries);
    }

    pub(super) fn clear_archive_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.analyzer.entries
            && !input.read(cx).text(cx).is_empty()
        {
            input.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
    }

    pub(super) fn refresh_analysis(&mut self, cx: &mut Context<Self>) {
        if self.view == View::Analyzer && self.analyzer.usage_changed(self.current(cx)) {
            self.analyzer.usage = self
                .current(cx)
                .and_then(|reactor| reactor.usage.as_ref().map(Arc::downgrade));
            if matches!(self.analyzer.tree.filter, Filter::Usage(_)) {
                self.filter_dependencies(cx);
            }
        }
    }

    pub(super) fn rebuild_analyzer(&mut self, cx: &mut Context<Self>) {
        let Some(reactor) = self.current(cx) else {
            return;
        };
        let Some(model) = &reactor.model else { return };
        let Some(graph) = &model.graph else { return };
        self.analyzer.usage = reactor.usage.as_ref().map(Arc::downgrade);
        let tree = &mut self.analyzer.tree;
        tree.module = self.module.as_ref().and_then(|module| {
            model
                .modules
                .iter()
                .position(|item| module_id(item) == *module)
        });
        tree.query = self
            .analyzer
            .search
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).trim().to_ascii_lowercase())
            .unwrap_or_default();
        if let Some(root) = graph.root(tree.module.unwrap_or_default()) {
            tree.expanded.insert(root);
        }
        if tree.flat() {
            self.filter_dependencies(cx);
            return;
        } else {
            tree.rebuild(graph, model.modules.len());
        }
        self.analyzer.selected = tree
            .visible
            .get(1)
            .filter(|id| graph.node(**id).is_some_and(|node| node.depth == 1))
            .or_else(|| tree.visible.first())
            .copied();
    }

    fn filter_dependencies(&mut self, cx: &mut Context<Self>) {
        let Some(reactor) = self.current(cx) else {
            return;
        };
        let Some(model) = &reactor.model else { return };
        let Some(graph) = model.graph.clone() else {
            return;
        };
        let usage = reactor.usage.clone();
        let query = self
            .analyzer
            .search
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).trim().to_ascii_lowercase())
            .unwrap_or_default();
        let filter = self.analyzer.tree.filter;
        let module = self.analyzer.tree.module;
        self.analyzer.clear_selection();
        self.analyzer.tree.query = query.clone();
        self.cursor = 0;
        self.in_projects = false;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        if self.analyzer.tree.flat() {
            self.analyzer.tree.visible.clear();
            let timer = cx.background_executor().timer(Duration::from_millis(90));
            self.analyzer.filtering = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let visible = cx
                    .background_spawn(async move {
                        Tree::search(&graph, usage.as_deref(), module, filter, &query)
                    })
                    .await;
                let Some(this) = this.upgrade() else { return };
                this.update(cx, |this, cx| {
                    this.analyzer.tree.visible = visible;
                    this.analyzer.selected = this.analyzer.tree.visible.first().copied();
                    this.analyzer.filtering = None;
                    cx.notify();
                });
            }));
        } else {
            let count = model.modules.len();
            self.analyzer.tree.rebuild(&graph, count);
            self.analyzer.selected = self.analyzer.tree.visible.first().copied();
        }
        cx.notify();
    }

    fn choose_node(&mut self, id: MavenNodeId, expand: bool, cx: &mut Context<Self>) {
        let Some(model) = self.model.upgrade() else {
            return;
        };
        let Some(graph) = &model.graph else { return };
        let Some(index) = self
            .analyzer
            .tree
            .visible
            .iter()
            .position(|item| *item == id)
        else {
            return;
        };
        self.in_projects = false;
        self.cursor = index;
        self.analyzer.select(Some(id));
        let tree = &mut self.analyzer.tree;
        if expand && !tree.flat() && graph.node(id).is_some_and(|node| !node.children.is_empty()) {
            if !tree.expanded.remove(&id) {
                tree.expanded.insert(id);
            }
            tree.rebuild(graph, model.modules.len());
        }
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    pub(super) fn analyze_path(
        &mut self,
        path: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.model.upgrade() else {
            return;
        };
        let index = self
            .module
            .as_ref()
            .and_then(|module| {
                model
                    .modules
                    .iter()
                    .position(|candidate| module_id(candidate) == *module)
            })
            .or_else(|| model.root_index(self.directory.as_deref()?));
        let occurrence = model.graph.as_ref().and_then(|graph| {
            let mut current = graph.root(index?)?;
            for coordinate in path {
                current = graph.node(current)?.children.iter().copied().find(|id| {
                    graph.node(*id).is_some_and(|node| {
                        node.resolution == MavenResolution::Selected
                            && &node.coordinate == coordinate
                    })
                })?;
            }
            Some(current)
        });
        if let Some(id) = occurrence {
            self.show(View::Analyzer, cx);
            self.reveal_node(id, window, cx);
        } else {
            self.show(View::Dependencies, cx);
        }
    }

    fn reveal_node(&mut self, id: MavenNodeId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = self.model.upgrade() else {
            return;
        };
        let Some(graph) = &model.graph else { return };
        let Some(node) = graph.node(id) else { return };
        if self
            .analyzer
            .tree
            .module
            .is_some_and(|module| module != node.module)
        {
            self.module = model.modules.get(node.module).map(module_id);
            self.analyzer.tree.module = Some(node.module);
        }
        if !self.analyzer.tree.query.is_empty()
            && let Some(input) = &self.analyzer.search
        {
            input.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.analyzer.filtering = None;
        self.analyzer.tree.reveal(graph, model.modules.len(), id);
        self.choose_node(id, false, cx);
        window.focus(&self.focus, cx);
    }

    pub(super) fn analyzer_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if key == "/" {
            if let Some(input) = &self.analyzer.search {
                window.focus(&input.focus_handle(cx), cx);
            }
            return true;
        }
        let tree = &self.analyzer.tree;
        let Some(id) = self
            .analyzer
            .selected
            .or_else(|| tree.visible.first().copied())
        else {
            return false;
        };
        let Some(model) = self.model.upgrade() else {
            return false;
        };
        let Some(node) = model.graph.as_ref().and_then(|graph| graph.node(id)) else {
            return false;
        };
        let cursor = tree
            .visible
            .iter()
            .position(|item| *item == id)
            .unwrap_or_default();
        let index = match key {
            "up" => cursor.saturating_sub(1),
            "down" => (cursor + 1).min(tree.visible.len().saturating_sub(1)),
            "home" => 0,
            "end" => tree.visible.len().saturating_sub(1),
            "enter" | "space" | "right" if tree.flat() => {
                self.reveal_node(id, window, cx);
                return true;
            }
            "right" if tree.expanded.contains(&id) && !node.children.is_empty() => cursor + 1,
            "left" if !tree.expanded.contains(&id) || node.children.is_empty() => {
                if let Some(parent) = node.parent {
                    self.reveal_node(parent, window, cx);
                    return true;
                }
                return false;
            }
            "left" | "right" | "enter" | "space" => {
                self.choose_node(id, true, cx);
                return true;
            }
            _ => return false,
        };
        if let Some(id) = tree.visible.get(index) {
            self.choose_node(*id, false, cx);
        }
        true
    }
}

impl MavenPanel {
    fn activate_detail(&mut self, link: Link, window: &mut Window, cx: &mut Context<Self>) {
        self.analyzer.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.analyzer.error = None;
        self.analyzer.loading = None;
        match link {
            Link::ShowPaths => self.analyzer.paths_open = !self.analyzer.paths_open,
            Link::Node(id) => {
                let paths_open = self.analyzer.paths_open;
                self.reveal_node(id, window, cx);
                self.analyzer.paths_open = paths_open;
            }
            Link::Paths(page) => self.analyzer.paths = page,
            Link::Children(page) => self.analyzer.children = page,
            Link::Page(page) => self.analyzer.page = page,
            Link::Class(class) => self.analyzer.class = Some(class),
            Link::Package(package) => {
                self.analyzer.kind = Some(EntryKind::Class);
                self.analyzer.page = 0;
                if let Some(entries) = &self.analyzer.entries {
                    entries.update(cx, |editor, cx| {
                        editor.set_text(format!("{package}."), window, cx)
                    });
                }
            }
            Link::Inspect
            | Link::CachedPom
            | Link::Pom(..)
            | Link::Source(_)
            | Link::References(_) => {
                if matches!(link, Link::Inspect)
                    && let Some(entries) = &self.analyzer.entries
                {
                    entries.update(cx, |editor, cx| editor.set_text("", window, cx));
                }
                self.load_detail(link, cx)
            }
        }
        cx.notify();
    }

    fn load_detail(&mut self, link: Link, cx: &mut Context<Self>) {
        let Some(id) = self.analyzer.selected else {
            return;
        };
        let Some(model) = self.model.upgrade() else {
            return;
        };
        let Some(node) = model.graph.as_ref().and_then(|graph| graph.node(id)) else {
            return;
        };
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let Some(repository) = self.store.update(cx, |store, cx| {
            store.analyzer_repository(&directory, &model, cx)
        }) else {
            self.analyzer.clear_selection();
            self.analyzer.error = Some(ui::t("Check trust, Maven sync and repository settings"));
            return;
        };
        let coordinate = node.coordinate.clone();
        let references = matches!(link, Link::References(_));
        let cached_pom = matches!(link, Link::CachedPom);
        let cache = if self
            .store
            .read(cx)
            .get(&directory)
            .is_some_and(|project| project.repository.is_some())
            || self.store.read(cx).settings().local_repository.is_some()
        {
            ui::t("Configured cache")
        } else {
            ui::t("Default cache only · Maven settings may differ")
        };
        let read: Task<anyhow::Result<Loaded>> = match link {
            Link::Inspect => {
                let repository = repository.clone();
                cx.background_spawn(async move {
                    archive::inspect(&repository, &coordinate)
                        .await
                        .map(Loaded::Artifact)
                })
            }
            Link::CachedPom | Link::Pom(..) => {
                let (pom, line) = if let Link::Pom(pom, line) = link {
                    (pom, line)
                } else {
                    (coordinate, None)
                };
                let source = model
                    .modules
                    .iter()
                    .find(|module| !cached_pom && module.coordinate() == pom)
                    .map(|module| module.directory().map(PathBuf::from));
                let origin = if source.is_some() {
                    ui::t("Module")
                } else {
                    cache
                };
                let directory = directory.clone();
                let repository = repository.clone();
                cx.background_spawn(async move {
                    let text = match source {
                        Some(Some(module)) => archive::read_module_pom(&directory, &module)?,
                        Some(None) => anyhow::bail!("Unknown module directory"),
                        None => archive::read_pom(&repository, &pom).await?,
                    };
                    Ok(Loaded::Document(Document::new(
                        format!("{origin} · pom.xml · {pom}"),
                        text,
                        line,
                    )))
                })
            }
            Link::Source(entry) => {
                let repository = repository.clone();
                cx.background_spawn(async move {
                    let text = archive::read_source(&repository, &coordinate, &entry).await?;
                    Ok(Loaded::Document(Document::new(
                        format!("{cache} · {entry}"),
                        text,
                        None,
                    )))
                })
            }
            Link::References(class) => {
                let Some(binary) = self
                    .analyzer
                    .artifact
                    .as_ref()
                    .and_then(|artifact| artifact.jar.clone())
                else {
                    return;
                };
                let request = self.store.update(cx, |store, cx| {
                    store.class_references(
                        &directory,
                        &model,
                        node.module,
                        binary,
                        class.clone(),
                        cx,
                    )
                });
                let title = ui::t("Project references at query time");
                let skipped = ui::t("Omitted");
                cx.background_spawn(async move {
                    let result = request.await?;
                    let mut lines = Vec::new();
                    for usage in &result.project {
                        lines.push(format!(
                            "{}  {}  {}:{}",
                            usage.module.as_deref().unwrap_or("—"),
                            usage.label,
                            usage.range.start.line.saturating_add(1),
                            usage.range.start.character.saturating_add(1)
                        ));
                    }
                    let mut title = format!(
                        "{title} · {class} · {} · {skipped} {}",
                        lines.len(),
                        result.omitted
                    );
                    if result.is_partial() {
                        title.push_str(" · ");
                        title.push_str(ui::t("Partial results"));
                    }
                    Ok(Loaded::Document(Document {
                        title,
                        lines,
                        highlight: None,
                    }))
                })
            }
            _ => return,
        };
        let failure = if references {
            ui::t("JDT could not verify the class and module classpath")
        } else {
            ui::t("Missing, unsupported or unsafe local artifact")
        };
        self.analyzer.loading = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if this.view != View::Analyzer
                    || this.analyzer.selected != Some(id)
                    || this.directory.as_ref() != Some(&directory)
                    || !this.active
                {
                    return;
                }
                if this
                    .store
                    .update(cx, |store, cx| {
                        store.analyzer_repository(&directory, &model, cx)
                    })
                    .as_ref()
                    != Some(&repository)
                {
                    this.analyzer.clear_selection();
                    cx.notify();
                    return;
                }
                this.analyzer.loading = None;
                match result {
                    Ok(Loaded::Artifact(artifact)) => {
                        this.analyzer.artifact = Some(artifact);
                        this.analyzer.kind = Some(EntryKind::Package);
                    }
                    Ok(Loaded::Document(document)) => {
                        this.analyzer.scroll = UniformListScrollHandle::new();
                        this.analyzer.scroll.scroll_to_item(
                            document.highlight.unwrap_or_default().saturating_sub(2),
                            ScrollStrategy::Top,
                        );
                        this.analyzer.document = Some(document);
                    }
                    Err(_) => this.analyzer.error = Some(failure),
                }
                cx.notify();
            });
        }));
    }

    fn analyze_bytecode(&mut self, cx: &mut Context<Self>) {
        if self.can_execute(cx)
            && let Some(directory) = self.directory.clone()
        {
            self.store
                .update(cx, |store, cx| store.analyze_dependencies(&directory, cx));
            if self.analyzer.tree.query.is_empty() {
                self.analyzer.tree.filter = Filter::Usage(BytecodeUsage::Undeclared);
            } else {
                self.analyzer.tree.filter = Filter::Tree;
            }
            self.filter_dependencies(cx);
        }
    }

    fn paths(
        &self,
        rows: &mut Vec<Detail>,
        graph: &MavenDependencyGraph,
        model: &MavenModel,
        id: MavenNodeId,
        node: &MavenNode,
    ) {
        let mut edge = |title: &str, other: MavenNodeId| {
            if let Some(target) = graph.node(other) {
                rows.push(
                    Detail::new(
                        title,
                        format!("{} · {}", target.coordinate, resolution(target)),
                    )
                    .link(Link::Node(other)),
                );
            }
        };
        if let Some(winner) = node.winner
            && winner != id
        {
            edge(ui::t("Selected path"), winner);
        }
        if let Some(parent) = node.parent
            && let Some(upstream) = graph.node(parent)
        {
            edge(ui::t("Introduced by"), parent);
            for ancestor in graph.path(parent).into_iter().take(upstream.depth) {
                edge(ui::t("Upstream"), ancestor);
            }
        }
        for child in node.children.iter().skip(self.analyzer.children).take(PAGE) {
            edge(ui::t("Downstream"), *child);
        }
        pages(
            rows,
            node.children.len(),
            self.analyzer.children,
            Link::Children,
        );
        let paths = graph.occurrences(id);
        if paths.len() > 1 {
            rows.push(Detail::new(
                ui::t("All paths in reactor"),
                paths.len().to_string(),
            ));
            for other in paths.iter().skip(self.analyzer.paths).take(PAGE) {
                if let Some(other_node) = graph.node(*other)
                    && let Some(module) = model.modules.get(other_node.module)
                {
                    let parent = other_node
                        .parent
                        .and_then(|parent| graph.node(parent))
                        .map(|parent| parent.coordinate.as_str())
                        .unwrap_or("—");
                    rows.push(
                        Detail::new(
                            &module.artifact_id,
                            format!(
                                "{} · {parent} → {}",
                                resolution(other_node),
                                other_node.coordinate
                            ),
                        )
                        .link(Link::Node(*other)),
                    );
                }
            }
            pages(rows, paths.len(), self.analyzer.paths, Link::Paths);
        }
    }

    fn evidence(
        &self,
        project: &MavenProject,
        model: &MavenModel,
        graph: &MavenDependencyGraph,
        id: MavenNodeId,
        node: &MavenNode,
    ) -> Vec<Detail> {
        let Some(module) = model.modules.get(node.module) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if !graph.is_complete(node.module) {
            rows.push(
                Detail::new(
                    ui::t("Incomplete Maven paths"),
                    ui::t("Check the selected tree in Dependencies"),
                )
                .warn(),
            );
        }
        if self.analyzer.paths_open {
            rows.push(Detail::new(ui::t("Back"), &node.coordinate).link(Link::ShowPaths));
            self.paths(&mut rows, graph, model, id, node);
            return rows;
        }
        rows.push(Detail::new(resolution(node), &node.coordinate));
        if node.depth > 0 {
            let optional = if node.optional == Some(true) {
                format!(" · {}", ui::t("Optional"))
            } else {
                String::new()
            };
            rows.push(Detail::new(
                ui::t("Dependency scope"),
                format!("{}{optional}", node.scope),
            ));
            if let Some(winner_id) = node.winner
                && let Some(winner) = graph.node(winner_id)
                && matches!(node.resolution, MavenResolution::Conflict(_))
            {
                let reason = if winner.depth < node.depth {
                    ui::t("Nearer path selected")
                } else if winner.depth == node.depth && winner_id < id {
                    ui::t("Earlier path at equal depth")
                } else {
                    ui::t("Maven mediation")
                };
                rows.push(
                    Detail::new(reason, &winner.coordinate)
                        .link(Link::Node(winner_id))
                        .warn(),
                );
            }
            for (field, value) in [
                (ui::t("Managed from version"), &node.version_managed_from),
                (ui::t("Managed from scope"), &node.scope_managed_from),
                (ui::t("Updated from scope"), &node.scope_updated_from),
                (ui::t("Scope not changed to"), &node.scope_not_updated_to),
            ] {
                if let Some(value) = value {
                    rows.push(Detail::new(field, value));
                }
            }
            if node.resolution == MavenResolution::Selected {
                if let Some(finding) = project
                    .usage
                    .as_ref()
                    .and_then(|report| report.get(node.module, &node.coordinate))
                {
                    rows.push(Detail::new(
                        ui::t("Compiled bytecode"),
                        usage_title(finding.usage),
                    ));
                    if finding.test_only && finding.usage != BytecodeUsage::TestOnly {
                        rows.push(Detail::new(
                            ui::t("Dependency scope"),
                            usage_title(BytecodeUsage::TestOnly),
                        ));
                    }
                    if finding.usage == BytecodeUsage::PossiblyUnused {
                        rows.push(Detail::new(ui::t("Review manually"),ui::t("Reflection, services, processors, resources or framework loading may still require this dependency")).warn());
                    }
                    for class in &finding.classes {
                        rows.push(Detail::new(ui::t("Referenced class"), class));
                    }
                } else {
                    rows.push(Detail::new(
                        ui::t("Compiled bytecode"),
                        ui::t("No usage evidence"),
                    ));
                }
            }
            rows.push(
                Detail::new(
                    ui::t("Inspect local artifact"),
                    ui::t("JAR, sources, classpath and versions"),
                )
                .link(Link::Inspect),
            );
        }
        rows.push(
            Detail::new(
                ui::t("Dependency paths"),
                format!(
                    "↑ {}   ↓ {}   ·   {} {}",
                    node.depth,
                    node.children.len(),
                    graph.occurrences(id).len(),
                    ui::t("Occurrences")
                ),
            )
            .link(Link::ShowPaths),
        );
        rows.push(Detail::pom(ui::t("Module"), &module.coordinate(), None));
        if let Some(parent) = &module.parent {
            rows.push(Detail::pom(ui::t("Parent POM"), parent, None));
        }
        if !module.repositories.is_empty() {
            rows.push(Detail::new(
                ui::t("Configured repositories"),
                module.repositories.join(", "),
            ));
        }
        let declaration = node
            .declaration
            .and_then(|index| module.dependencies.get(index));
        if let Some(parent) = node.parent.and_then(|parent| graph.node(parent))
            && declaration.is_none()
        {
            rows.push(Detail::pom(
                ui::t("Introducing POM"),
                &parent.coordinate,
                None,
            ));
        }
        for (name, item) in [
            (ui::t("Declaration"), declaration),
            (
                ui::t("Dependency management"),
                node.managed.and_then(|index| module.managed.get(index)),
            ),
        ] {
            if let Some(item) = item {
                rows.push(Detail::new(
                    name,
                    format!("{} · {}", item.coordinate, item.scope),
                ));
                if let Some(pom) = &item.declaration {
                    rows.push(Detail::pom(
                        ui::t("Declared in"),
                        pom,
                        item.declaration_line,
                    ));
                }
                if let Some(pom) = &item.origin {
                    rows.push(Detail::pom(
                        ui::t("Version source / BOM"),
                        pom,
                        item.origin_line,
                    ));
                }
                for exclusion in &item.exclusions {
                    rows.push(Detail::new(ui::t("Exclusion"), exclusion));
                }
            }
        }
        rows
    }

    fn artifact_details(
        &self,
        project: &MavenProject,
        model: &MavenModel,
        node: &MavenNode,
        artifact: &Artifact,
        kind: EntryKind,
        cx: &App,
    ) -> Vec<Detail> {
        let mut rows = Vec::new();
        let store = self.store.read(cx);
        let cache = if project.repository.is_some() || store.settings().local_repository.is_some() {
            ui::t("Configured cache")
        } else {
            ui::t("Default cache only · Maven settings may differ")
        };
        rows.push(Detail::new(cache, &node.coordinate));
        let library = store.java_snapshot(project, cx).and_then(|snapshot| {
            let module = model.modules.get(node.module)?.directory()?;
            let binary = artifact.jar.as_ref()?;
            let module = snapshot.module(module)?;
            Some(module.libraries.iter().any(|item| &item.binary == binary))
        });
        rows.push(Detail::new(
            ui::t("JDT module classpath"),
            match library {
                Some(true) => ui::t("Exact JAR path found"),
                Some(false) => ui::t("No exact path match"),
                None => ui::t("Unknown"),
            },
        ));
        for (title, file, origins) in [
            (ui::t("JAR"), &artifact.jar, &artifact.origins),
            (
                ui::t("Source JAR"),
                &artifact.sources,
                &artifact.source_origins,
            ),
            ("POM", &artifact.pom, &artifact.pom_origins),
        ] {
            let mut row = if let Some(path) = file {
                Detail::new(
                    title,
                    format!(
                        "{} · {}",
                        origin_names(origins),
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                )
            } else {
                Detail::new(title, ui::t("Not cached"))
            };
            if title == "POM" && file.is_some() {
                row = row.link(Link::CachedPom);
            }
            rows.push(row);
        }
        if let Some(upgrade) = &artifact.upgrade {
            let availability = if upgrade.cached {
                ui::t("Cached")
            } else {
                ui::t("Metadata only")
            };
            rows.push(Detail::new(
                ui::t("Upgrade candidate · verify compatibility"),
                if upgrade.metadata.is_empty() {
                    format!("{} · {availability}", upgrade.version)
                } else {
                    format!(
                        "{} · {availability} · {}",
                        upgrade.version,
                        upgrade.metadata.join(", ")
                    )
                },
            ));
        } else {
            rows.push(Detail::new(
                ui::t("Upgrade candidate"),
                ui::t("No newer stable release in local evidence"),
            ));
        }
        for risk in &artifact.risks {
            rows.push(
                Detail::new(
                    ui::t("Possible implicit use"),
                    match risk {
                        UsageRisk::ServiceLoader => "ServiceLoader",
                        UsageRisk::AnnotationProcessor => ui::t("Annotation processor"),
                        UsageRisk::Framework => ui::t("Framework metadata"),
                        UsageRisk::Runtime => ui::t("Runtime loading"),
                        UsageRisk::Resources => ui::t("Resources"),
                    },
                )
                .warn(),
            );
        }
        if let Some(class) = &self.analyzer.class {
            rows.insert(
                0,
                Detail::new(ui::t("Find project references"), class)
                    .link(Link::References(class.clone())),
            );
            rows.insert(
                1,
                if let Some(source) = artifact.source_for(class) {
                    Detail::new(ui::t("Open source"), source).link(Link::Source(source.into()))
                } else {
                    Detail::new(ui::t("Source JAR"), ui::t("No matching source entry"))
                },
            );
        }
        let query = self
            .analyzer
            .entries
            .as_ref()
            .map(|input| input.read(cx).text(cx))
            .unwrap_or_default();
        let entries = artifact.page(kind, &query, self.analyzer.page, PAGE + 1);
        for entry in entries.iter().take(PAGE).copied() {
            let row = Detail::new(entry_title(kind), entry);
            rows.push(match kind {
                EntryKind::Package => row.link(Link::Package(entry.into())),
                EntryKind::Class => row.link(Link::Class(entry.into())),
                EntryKind::Source => row.link(Link::Source(entry.into())),
                EntryKind::Resource => row,
            });
        }
        pages(
            &mut rows,
            self.analyzer.page + entries.len(),
            self.analyzer.page,
            Link::Page,
        );
        rows
    }
}

fn pages(rows: &mut Vec<Detail>, count: usize, offset: usize, link: fn(usize) -> Link) {
    if offset > 0 {
        rows.push(Detail::new(ui::t("Previous page"), "").link(link(offset.saturating_sub(PAGE))));
    }
    if offset + PAGE < count {
        rows.push(Detail::new(ui::t("Next page"), "").link(link(offset + PAGE)));
    }
}

fn entry_title(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Package => ui::t("Packages"),
        EntryKind::Class => ui::t("Classes"),
        EntryKind::Source => ui::t("Sources"),
        EntryKind::Resource => ui::t("Resources"),
    }
}

impl MavenPanel {
    fn dependency_row(
        &self,
        graph: &MavenDependencyGraph,
        index: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let tree = &self.analyzer.tree;
        let id = *tree.visible.get(index)?;
        let node = graph.node(id)?;
        let selected = self.analyzer.selected == Some(id);
        let (icon, tone) = match node.resolution {
            MavenResolution::Conflict(_) | MavenResolution::Unknown => {
                (IconName::Warning, Color::Warning)
            }
            MavenResolution::Selected if !tree.flat() && !node.children.is_empty() => (
                if tree.expanded.contains(&id) {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                Color::Default,
            ),
            MavenResolution::Selected => (IconName::Box, Color::Accent),
            _ => (IconName::Dash, Color::Muted),
        };
        let status = resolution(node);
        let scope = if node.resolution == MavenResolution::Selected {
            node.scope.clone()
        } else {
            status.clone()
        };
        let description = format!("{} · {status} · {}", node.coordinate, node.scope);
        let title = node
            .coordinate
            .split_once(':')
            .map(|(_, name)| name)
            .unwrap_or(&node.coordinate);
        Some(
            ListItem::new(("maven-dependency", id.index()))
                .height(rems_from_px(26_f32))
                .indent_level(if tree.flat() { 0 } else { node.depth.min(6) })
                .toggle_state(selected)
                .start_slot(Icon::new(icon).size(IconSize::Small).color(tone))
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div().min_w_0().flex_1().child(
                                Label::new(title.to_owned())
                                    .size(LabelSize::Small)
                                    .truncate()
                                    .color(if selected {
                                        Color::Accent
                                    } else if node.resolution == MavenResolution::Selected {
                                        Color::Default
                                    } else {
                                        Color::Muted
                                    }),
                            ),
                        )
                        .child(Label::new(scope).size(LabelSize::XSmall).color(
                            if tone == Color::Warning {
                                Color::Warning
                            } else {
                                Color::Muted
                            },
                        )),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.view == View::Analyzer
                        && this.analyzer.tree.visible.get(index) == Some(&id)
                    {
                        window.focus(&this.focus, cx);
                        this.choose_node(id, true, cx);
                    }
                }))
                .into_any_element(),
        )
    }

    fn detail_list(&self, rows: Vec<Detail>, cx: &Context<Self>) -> AnyElement {
        let selection = self.analyzer.selected;
        let model = self.model.clone();
        uniform_list(
            "maven-evidence",
            rows.len(),
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let row = rows.get(index)?;
                        let description = format!("{}  {}", row.title, row.value);
                        let tone = if row.warning {
                            Color::Warning
                        } else if row.link.is_some() {
                            Color::Accent
                        } else {
                            Color::Muted
                        };
                        Some(
                            ListItem::new(("maven-evidence-item", index))
                                .height(rems_from_px(25_f32))
                                .aria_label(description.clone())
                                .tooltip(Tooltip::text(description))
                                .selectable(row.link.is_some())
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .w_full()
                                        .min_w_0()
                                        .child(
                                            Label::new(row.title.clone())
                                                .size(LabelSize::Small)
                                                .color(tone)
                                                .truncate(),
                                        )
                                        .when(!row.value.is_empty(), |line| {
                                            line.child(
                                                div().flex_1().min_w_0().child(
                                                    Label::new(row.value.clone())
                                                        .size(LabelSize::Small)
                                                        .truncate(),
                                                ),
                                            )
                                        }),
                                )
                                .when_some(row.link.clone(), |item, link| {
                                    let model = model.clone();
                                    item.aria_role(gpui::Role::Button)
                                        .end_slot(
                                            Icon::new(IconName::ChevronRight)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.view == View::Analyzer
                                                && this.analyzer.selected == selection
                                                && this.model.ptr_eq(&model)
                                            {
                                                this.activate_detail(link.clone(), window, cx);
                                            }
                                        }))
                                }),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.analyzer.scroll)
        .into_any_element()
    }

    fn document_view(&self, document: &Document, cx: &Context<Self>) -> AnyElement {
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .w_full()
                    .px_1()
                    .gap_1()
                    .h_7()
                    .flex_shrink_0()
                    .child(
                        Button::new("maven-close-document", ui::t("Back"))
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.analyzer.document = None;
                                this.analyzer.scroll = UniformListScrollHandle::new();
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new(document.title.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    ),
            )
            .child(
                div().flex_1().min_h_0().w_full().child(
                    uniform_list(
                        "maven-read-only",
                        document.lines.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|index| {
                                    let document = this.analyzer.document.as_ref()?;
                                    let text = document.lines.get(index)?;
                                    let highlighted = document.highlight == Some(index);
                                    let line = text.chars().take(4096).collect::<String>();
                                    Some(
                                        h_flex()
                                            .id(("maven-document-line", index))
                                            .h_5()
                                            .gap_2()
                                            .px_2()
                                            .w_full()
                                            .when(highlighted, |row| {
                                                row.bg(cx.theme().colors().element_selected)
                                            })
                                            .child(
                                                Label::new((index + 1).to_string())
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            )
                                            .child(
                                                Label::new(line.clone())
                                                    .size(LabelSize::Small)
                                                    .truncate(),
                                            )
                                            .tooltip(Tooltip::text(line)),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.analyzer.scroll)
                    .size_full(),
                ),
            )
            .into_any_element()
    }

    fn detail_view(
        &self,
        project: &MavenProject,
        model: &MavenModel,
        graph: &MavenDependencyGraph,
        cx: &Context<Self>,
    ) -> AnyElement {
        let state = &self.analyzer;
        if let Some(document) = &state.document {
            return self.document_view(document, cx);
        }
        let Some((id, node)) = state
            .selected
            .and_then(|id| graph.node(id).map(|node| (id, node)))
        else {
            let text = if let Some(error) = state.error {
                error
            } else if state.filtering.is_some() || self.busy(cx) {
                ui::t("Loading…")
            } else if matches!(state.tree.filter, Filter::Usage(_)) && project.usage.is_none() {
                ui::t("Compile and analyze to check bytecode usage")
            } else if state.tree.visible.is_empty() {
                ui::t("No matching dependencies")
            } else {
                ui::t("Select a dependency to inspect its paths")
            };
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new(text).color(Color::Muted).size(LabelSize::Small))
                .into_any_element();
        };
        let rows = match (state.kind, &state.artifact) {
            (Some(kind), Some(artifact)) => {
                self.artifact_details(project, model, node, artifact, kind, cx)
            }
            _ => self.evidence(project, model, graph, id, node),
        };
        let message = state
            .error
            .or_else(|| state.loading.as_ref().map(|_| ui::t("Loading…")));
        v_flex()
            .size_full()
            .when_some(state.kind, |body, kind| {
                body.child(
                    h_flex()
                        .h_7()
                        .flex_shrink_0()
                        .px_1()
                        .w_full()
                        .gap_1()
                        .child(
                            Button::new("maven-close-archive", ui::t("Back"))
                                .label_size(LabelSize::Small)
                                .tab_index(0_isize)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.analyzer.kind = None;
                                    this.analyzer.artifact = None;
                                    this.analyzer.class = None;
                                    this.analyzer.loading = None;
                                    this.analyzer.error = None;
                                    this.analyzer.page = 0;
                                    this.analyzer.scroll = UniformListScrollHandle::new();
                                    cx.notify();
                                })),
                        )
                        .children(
                            [
                                EntryKind::Package,
                                EntryKind::Class,
                                EntryKind::Resource,
                                EntryKind::Source,
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(index, entry)| {
                                Button::new(("maven-archive-tab", index), entry_title(entry))
                                    .tab_index(0_isize)
                                    .label_size(LabelSize::Small)
                                    .toggle_state(entry == kind)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.analyzer.loading = None;
                                        this.analyzer.error = None;
                                        this.analyzer.kind = Some(entry);
                                        this.analyzer.class = None;
                                        this.analyzer.page = 0;
                                        if let Some(input) = &this.analyzer.entries {
                                            input.update(cx, |editor, cx| {
                                                editor.set_text("", window, cx)
                                            });
                                        }
                                        this.analyzer.scroll = UniformListScrollHandle::new();
                                        cx.notify();
                                    }))
                            }),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .h_6()
                        .flex_shrink_0()
                        .bg(cx.theme().colors().editor_background)
                        .children(state.entries.clone()),
                )
            })
            .when_some(message, |body, message| {
                body.child(
                    Label::new(message)
                        .color(Color::Warning)
                        .size(LabelSize::Small),
                )
            })
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(self.detail_list(rows, cx)),
            )
            .into_any_element()
    }

    pub(super) fn analyzer_view(
        &self,
        project: &MavenProject,
        model: &MavenModel,
        sidebar: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(graph) = &model.graph else {
            return v_flex()
                .size_full()
                .justify_center()
                .items_center()
                .child(Label::new(ui::t("Verbose Maven paths unavailable")).color(Color::Warning))
                .child(
                    Button::new(
                        "maven-fallback-tree",
                        if sidebar {
                            View::Dependencies.label()
                        } else {
                            ui::t("Check the selected tree in Dependencies")
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.show(View::Dependencies, cx))),
                )
                .into_any_element();
        };
        let count = self.analyzer.tree.visible.len();
        let dependencies = uniform_list(
            "maven-tree",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let model = this.model.upgrade();
                let graph = model.as_ref().and_then(|model| model.graph.as_ref());
                range
                    .filter_map(|index| this.dependency_row(graph?, index, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll);
        let analyze = ui::t("Compile and analyze");
        let explanation = ui::t(
            "Run test-compile and dependency:analyze-only for this reactor using the Maven runner",
        );
        let toolbar = h_flex()
            .w_full()
            .px_2()
            .gap_1()
            .h_8()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .h_6()
                    .px_1p5()
                    .gap_1()
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .children(self.analyzer.search.clone()),
            )
            .child(
                Label::new(count.to_string())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(self.filter_menu(sidebar, cx))
            .map(|bar| {
                if sidebar {
                    bar.child(
                        IconButton::new("maven-analyze", IconName::PlayOutlined)
                            .aria_label(analyze)
                            .tab_index(0_isize)
                            .disabled(!self.can_execute(cx))
                            .tooltip(Tooltip::text(explanation))
                            .on_click(cx.listener(|this, _, _, cx| this.analyze_bytecode(cx))),
                    )
                } else {
                    bar.child(
                        Button::new("maven-analyze", analyze)
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .disabled(!self.can_execute(cx))
                            .tooltip(Tooltip::text(explanation))
                            .on_click(cx.listener(|this, _, _, cx| this.analyze_bytecode(cx))),
                    )
                }
            });
        v_flex()
            .size_full()
            .child(toolbar)
            .child(
                (if sidebar { v_flex() } else { h_flex() })
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .when(sidebar, |pane| pane.h(relative(0.4)).w_full().border_b_1())
                            .when(!sidebar, |pane| pane.w(relative(0.4)).h_full().border_r_1())
                            .border_color(cx.theme().colors().border_variant)
                            .child(dependencies),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .when(sidebar, |pane| pane.w_full())
                            .when(!sidebar, |pane| pane.h_full())
                            .overflow_hidden()
                            .child(self.detail_view(project, model, graph, cx)),
                    ),
            )
            .into_any_element()
    }

    fn filter_menu(&self, sidebar: bool, cx: &Context<Self>) -> AnyElement {
        let filter = self.analyzer.tree.filter;
        let panel = cx.weak_entity();
        PopoverMenu::new("maven-filter")
            .map(|menu| {
                if sidebar {
                    menu.trigger_with_tooltip(
                        IconButton::new("maven-filter-button", IconName::Filter)
                            .tab_index(0_isize)
                            .aria_label(filter.title())
                            .when(filter != Filter::Tree, |button| {
                                button.icon_color(Color::Accent)
                            }),
                        Tooltip::text(filter.title()),
                    )
                } else {
                    menu.trigger(
                        Button::new("maven-filter-button", filter.title())
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    )
                }
            })
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for candidate in [
                        Filter::Tree,
                        Filter::Conflicts,
                        Filter::Usage(BytecodeUsage::Undeclared),
                        Filter::Usage(BytecodeUsage::PossiblyUnused),
                        Filter::Usage(BytecodeUsage::TestOnly),
                        Filter::Usage(BytecodeUsage::Used),
                    ] {
                        let panel = panel.clone();
                        menu = menu.toggleable_entry(
                            candidate.title(),
                            candidate == filter,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |this, cx| {
                                        this.analyzer.tree.filter = candidate;
                                        this.filter_dependencies(cx);
                                    });
                                }
                            },
                        );
                    }
                    menu
                }))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{dependency, module};
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn large_tree_only_expands_requested_modules_and_search_reaches_hidden_nodes()
    -> anyhow::Result<()> {
        let mut modules = Vec::new();
        let mut verbose = String::new();
        for index in 0..100 {
            let mut module = module();
            module.artifact_id = format!("app-{index}");
            module.tree.clear();
            writeln!(verbose, "org.example:app-{index}:pom:1")?;
            for item in 0..200 {
                let name = format!("artifact-{index}-{item}");
                let mut parent = dependency(&name);
                parent.children.push(dependency(&format!("{name}-child")));
                module.tree.push(parent);
                let (branch, indent) = if item == 199 {
                    ("\\-", "   ")
                } else {
                    ("+-", "|  ")
                };
                writeln!(verbose, "{branch} org.example:{name}:jar:1:compile")?;
                writeln!(
                    verbose,
                    "{indent}\\- org.example:{name}-child:jar:1:compile"
                )?;
            }
            modules.push(module);
        }
        let start = std::time::Instant::now();
        let graph = MavenDependencyGraph::parse(&modules, &verbose)?;
        let parsed = start.elapsed();
        assert_eq!(graph.iter(None).count(), 40_100);
        let mut tree = Tree::default();
        tree.rebuild(&graph, modules.len());
        assert_eq!(tree.visible.len(), 100);
        let module = graph.root(82).expect("module");
        tree.expanded.insert(module);
        let start = std::time::Instant::now();
        for _ in 0..100 {
            tree.rebuild(&graph, modules.len());
        }
        let expanded = start.elapsed();
        assert_eq!(tree.visible.len(), 300);
        let start = std::time::Instant::now();
        let result = Tree::search(&graph, None, None, Filter::Tree, "artifact-82-199-child");
        let searched = start.elapsed();
        assert_eq!(result.len(), 1);
        let id = *result.first().expect("matching path");
        assert!(!tree.visible.contains(&id));
        tree.expanded.extend(graph.path(id));
        tree.rebuild(&graph, modules.len());
        assert_eq!(tree.visible.len(), 301);
        assert!(tree.visible.contains(&id));
        assert!(
            Tree::search(&graph, None, Some(1), Filter::Tree, "artifact-82-199-child").is_empty()
        );
        println!("40100 nodes, parse {parsed:?}, 100 expansions {expanded:?}, search {searched:?}");
        Ok(())
    }

    #[test]
    fn conflict_filter_retains_omitted_occurrence_and_the_selected_path() -> anyhow::Result<()> {
        let mut module = module();
        module.tree = vec![dependency("old"), dependency("api")];
        let graph = MavenDependencyGraph::parse(
            &[module],
            "org.example:app:pom:1\n+- org.example:old:jar:1:compile\n|  \\- (org.example:api:jar:2:compile - omitted for conflict with 1)\n\\- org.example:api:jar:1:compile\n",
        )?;
        let conflicts = Tree::search(&graph, None, None, Filter::Conflicts, "api");
        assert_eq!(conflicts.len(), 1);
        let conflict = *conflicts.first().expect("conflict");
        let winner = graph
            .node(conflict)
            .and_then(|node| node.winner)
            .expect("winner");
        assert_eq!(graph.path(conflict).len(), 3);
        assert_eq!(graph.path(winner).len(), 2);
        assert_eq!(graph.occurrences(winner).len(), 2);
        let mut tree = Tree {
            filter: Filter::Conflicts,
            query: "api".into(),
            visible: conflicts,
            ..Tree::default()
        };
        assert!(!tree.query_changed(" API "));
        tree.reveal(&graph, 1, winner);
        assert!(tree.visible.contains(&winner));
        assert!(!tree.query_changed(""));
        assert!(tree.query_changed("old"));
        Ok(())
    }
}
