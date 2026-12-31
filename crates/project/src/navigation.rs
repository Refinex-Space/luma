mod locations;
pub use locations::{NavigationKind, NavigationReply};

use crate::{
    Location, Project, ProjectPath, WorktreeId,
    java_project::JavaSemanticState,
    symbol_trace::Document,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use collections::{HashMap, HashSet};
use gpui::{App, Entity, EntityId, WeakEntity};
use language::{Buffer, LanguageId, ToOffset as _};
use lsp::{LanguageServer, LanguageServerId};
use std::{
    cell::Cell,
    path::Path,
    rc::Rc,
    sync::{Arc, Weak},
};
use worktree::Snapshot;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NavigationScope {
    #[default]
    Project,
    Worktree,
    File,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Root {
    tree: EntityId,
    path: Arc<Path>,
    trust: Option<(EntityId, WorktreeTrustVersion)>,
}

impl Root {
    pub(crate) fn capture(project: &Project, id: WorktreeId, cx: &App) -> Option<Self> {
        let handle = project.worktree_for_id(id, cx)?;
        let tree = handle.read(cx);
        if !tree.is_local() || !tree.is_visible() {
            return None;
        }
        let trust = if let Some(store) = TrustedWorktrees::try_get_global(cx) {
            let version =
                store
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), id, cx)?;
            Some((store.entity_id(), version))
        } else {
            None
        };
        Some(Self {
            tree: handle.entity_id(),
            path: tree.abs_path(),
            trust,
        })
    }
}

struct Session {
    instance: Weak<LanguageServer>,
    version: Option<i32>,
}

struct Origin {
    project: WeakEntity<Project>,
    source: Document,
    root: Root,
    language: Option<LanguageId>,
    java: Option<JavaSemanticState>,
    servers: HashMap<LanguageServerId, Session>,
}

impl Origin {
    fn current(&self, project: &Project, cx: &App) -> bool {
        let id = self.source.path.worktree_id;
        if !project.is_local()
            || !self.source.current(project, cx)
            || Root::capture(project, id, cx).as_ref() != Some(&self.root)
            || self
                .java
                .is_some_and(|state| project.java_semantic_state(id, None) != state)
        {
            return false;
        }
        let buffer = self.source.buffer.read(cx);
        let lsp = project.lsp_store().read(cx);
        let active = lsp.relevant_server_ids_for_capability_check(&self.source.buffer, cx);
        buffer.language().map(|language| language.id()) == self.language
            && self.servers.iter().all(|(&id, session)| {
                active.contains(&id)
                    && lsp.language_server_for_id(id).is_some_and(|server| {
                        server.is_connected() && session.instance.ptr_eq(&Arc::downgrade(&server))
                    })
                    && session
                        .version
                        .is_none_or(|version| lsp.is_current_document_version(buffer, id, version))
            })
    }
}

#[derive(PartialEq)]
struct OpenDocument {
    entity: EntityId,
    version: clock::Global,
    language: Option<LanguageId>,
}

impl OpenDocument {
    fn capture(handle: &Entity<Buffer>, cx: &App) -> Self {
        let buffer = handle.read(cx);
        Self {
            entity: handle.entity_id(),
            version: buffer.version(),
            language: buffer.language().map(|language| language.id()),
        }
    }
}

struct Inputs {
    roots: HashMap<WorktreeId, (Root, Snapshot)>,
    opened: HashMap<ProjectPath, OpenDocument>,
}

/// Capture before dispatch. File names and anchored offsets alone cannot
/// identify the document the provider actually searched.
#[derive(Clone)]
pub struct NavigationQuery {
    origin: Rc<Origin>,
    inputs: Rc<Inputs>,
}

impl NavigationQuery {
    pub fn capture(project: &Entity<Project>, source: &Entity<Buffer>, cx: &App) -> Option<Self> {
        let owner = project.read(cx);
        if !owner.is_local() || owner.is_shared() || owner.is_disconnected(cx) {
            return None;
        }
        let file = Document::capture(owner, source, cx)?;
        let root = Root::capture(owner, file.path.worktree_id, cx)?;
        let language = source.read(cx).language().map(|language| language.id());
        let java = (file.path.path.extension() == Some("java"))
            .then(|| owner.java_semantic_state(file.path.worktree_id, None));
        let lsp = owner.lsp_store().read(cx);
        let mut servers = HashMap::default();
        for id in lsp.relevant_server_ids_for_capability_check(source, cx) {
            let server = lsp.language_server_for_id(id)?;
            servers.insert(
                id,
                Session {
                    instance: Arc::downgrade(&server),
                    version: lsp.current_document_version(source.read(cx), id),
                },
            );
        }
        let roots = owner
            .visible_worktrees(cx)
            .filter_map(|handle| {
                let tree = handle.read(cx);
                let id = tree.id();
                Some((id, (Root::capture(owner, id, cx)?, tree.snapshot())))
            })
            .collect();
        let opened = owner
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|handle| {
                let buffer = handle.read(cx);
                let file = buffer.file()?;
                let path = ProjectPath::from_file(file.as_ref(), cx);
                Some((path, OpenDocument::capture(&handle, cx)))
            })
            .collect();
        Some(Self {
            origin: Rc::new(Origin {
                project: project.downgrade(),
                source: file,
                root,
                language,
                java,
                servers,
            }),
            inputs: Rc::new(Inputs { roots, opened }),
        })
    }

    pub fn current(&self, cx: &App) -> bool {
        self.origin
            .project
            .upgrade()
            .is_some_and(|project| self.origin.current(project.read(cx), cx))
    }

    fn target(&self, project: &Project, buffer: &Entity<Buffer>, cx: &App) -> Option<Target> {
        let document = Document::capture(project, buffer, cx)?;
        let id = document.path.worktree_id;
        let (root, inputs) = self.inputs.roots.get(&id)?;
        if inputs.entry_for_path(&document.path.path) != Some(&document.entry)
            || Root::capture(project, id, cx).as_ref() != Some(root)
        {
            return None;
        }
        match self.inputs.opened.get(&document.path) {
            Some(input) if *input == OpenDocument::capture(buffer, cx) => {}
            None if !buffer.read(cx).is_dirty() => {}
            _ => return None,
        }
        Some(Target {
            language: buffer.read(cx).language().map(|language| language.id()),
            document,
            root: root.clone(),
        })
    }

    /// A verified JDT attachment is an editor-only location. It has no
    /// filesystem path, cannot enter a project search or scope selection, and
    /// must remain bound to the live provider for this imported class.
    pub fn resolve_for_editor(
        &self,
        mut locations: Vec<Location>,
        cx: &App,
    ) -> Option<NavigationResults> {
        if !matches!(locations.as_slice(), [only] if only.buffer.read(cx).file().is_none()) {
            return self.resolve(locations, cx);
        }
        let target = locations.pop()?;
        let Some(proof) = self.class_location(&target, cx) else {
            return self.resolve([target], cx);
        };
        let mut results = self.resolve([], cx)?.with_guard(proof);
        results.locations = Rc::from([target]);
        Some(results)
    }

    fn class_location(
        &self,
        target: &Location,
        cx: &App,
    ) -> Option<impl Fn(&App) -> bool + 'static> {
        let owner = self.origin.project.upgrade()?;
        let project = owner.read(cx);
        let store = project.lsp_store().read(cx);
        let class = store.java_class_origin(&target.buffer)?;
        let document = target.buffer.read(cx);
        let snapshot = document.as_text_snapshot();
        if self.origin.source.path.worktree_id != class.2
            || !self.origin.servers.contains_key(&class.0)
            || !store.is_java_class(&target.buffer)
            || !document.read_only()
            || !target.range.start.is_valid(snapshot)
            || !target.range.end.is_valid(snapshot)
            || target.range.start.to_offset(snapshot) > target.range.end.to_offset(snapshot)
        {
            return None;
        }
        let owner = owner.downgrade();
        let buffer = target.buffer.clone();
        let identity = OpenDocument::capture(&buffer, cx);
        Some(move |cx: &App| {
            owner.upgrade().is_some_and(|owner| {
                let store = owner.read(cx).lsp_store().read(cx);
                buffer.read(cx).read_only()
                    && buffer.read(cx).file().is_none()
                    && OpenDocument::capture(&buffer, cx) == identity
                    && store.java_class_origin(&buffer).as_ref() == Some(&class)
                    && store.is_java_class(&buffer)
            })
        })
    }

    pub fn resolve(
        &self,
        locations: impl IntoIterator<Item = Location>,
        cx: &App,
    ) -> Option<NavigationResults> {
        let project = self.origin.project.upgrade()?;
        let project = project.read(cx);
        if !self.origin.current(project, cx) {
            return None;
        }
        let mut targets = HashMap::default();
        let mut omitted = 0;
        let mut accepted = Vec::new();
        let mut seen = HashSet::default();
        for location in locations {
            let id = location.buffer.entity_id();
            let target = targets
                .entry(id)
                .or_insert_with(|| self.target(project, &location.buffer, cx));
            if target.is_none() {
                omitted += 1;
                continue;
            }
            let text = location.buffer.read(cx).as_text_snapshot();
            let range = &location.range;
            if !range.start.is_valid(text) || !range.end.is_valid(text) {
                omitted += 1;
                continue;
            }
            let start = range.start.to_offset(text);
            let end = range.end.to_offset(text);
            if end < start {
                omitted += 1;
            } else if seen.insert((id, start, end)) {
                accepted.push(location);
            }
        }
        // Do not pin the full worktree snapshots or unrelated open documents.
        let targets = targets
            .into_iter()
            .filter_map(|(id, target)| Some((id, target?)))
            .collect();
        Some(NavigationResults {
            origin: self.origin.clone(),
            targets: Rc::new(targets),
            positions: Rc::new(seen),
            locations: accepted.into(),
            omitted,
            incomplete_reason: None,
            guards: Vec::new(),
            expired: Rc::default(),
        })
    }
}

#[derive(Clone)]
struct Target {
    document: Document,
    root: Root,
    language: Option<LanguageId>,
}

impl Target {
    fn current(&self, project: &Project, cx: &App) -> bool {
        let buffer = self.document.buffer.read(cx);
        self.language == buffer.language().map(|language| language.id())
            && Root::capture(project, self.document.path.worktree_id, cx).as_ref()
                == Some(&self.root)
            && self.document.current(project, cx)
    }
}

type Guard = Rc<dyn Fn(&App) -> bool>;

#[derive(Clone)]
pub struct NavigationResults {
    origin: Rc<Origin>,
    targets: Rc<HashMap<EntityId, Target>>,
    locations: Rc<[Location]>,
    positions: Rc<HashSet<(EntityId, usize, usize)>>,
    omitted: usize,
    incomplete_reason: Option<gpui::SharedString>,
    guards: Vec<Guard>,
    expired: Rc<Cell<bool>>,
}

impl NavigationResults {
    pub fn belongs_to(&self, project: &Entity<Project>) -> bool {
        self.origin.project == project.downgrade()
    }

    pub fn current(&self, cx: &App) -> bool {
        if self.expired.get() {
            return false;
        }
        let current = self.origin.project.upgrade().is_some_and(|project| {
            let owner = project.read(cx);
            self.origin.current(owner, cx)
                && self.guards.iter().all(|guard| guard(cx))
                && self
                    .targets
                    .values()
                    .all(|target| target.current(owner, cx))
        });
        if !current {
            self.expired.set(true);
        }
        current
    }

    pub fn checked(&self, cx: &App) -> Option<&[Location]> {
        self.current(cx).then_some(&self.locations)
    }

    pub fn can_pin(&self) -> bool {
        !self.positions.is_empty() && self.positions.len() == self.locations.len()
    }

    pub fn source_path(&self) -> &ProjectPath {
        &self.origin.source.path
    }

    pub fn omitted(&self) -> usize {
        self.omitted
    }

    pub fn with_incomplete_reason(mut self, reason: gpui::SharedString) -> Self {
        self.incomplete_reason = Some(reason);
        self
    }

    pub fn incomplete_reason(&self) -> Option<&gpui::SharedString> {
        self.incomplete_reason.as_ref()
    }

    pub fn with_omitted(mut self, count: usize) -> Self {
        self.omitted = self.omitted.saturating_add(count);
        self
    }

    fn position(&self, location: &Location, cx: &App) -> Option<(EntityId, usize, usize)> {
        let text = location.buffer.read(cx).as_text_snapshot();
        let range = &location.range;
        if !range.start.is_valid(text) || !range.end.is_valid(text) {
            return None;
        }
        let key = (
            location.buffer.entity_id(),
            range.start.to_offset(text),
            range.end.to_offset(text),
        );
        self.positions.contains(&key).then_some(key)
    }

    pub fn in_scope(&self, location: &Location, scope: NavigationScope, cx: &App) -> bool {
        let Some(target) = self.targets.get(&location.buffer.entity_id()) else {
            return false;
        };
        let path = &target.document.path;
        let source = self.source_path();
        let selected = match scope {
            NavigationScope::Project => true,
            NavigationScope::Worktree => path.worktree_id == source.worktree_id,
            NavigationScope::File => path == source,
        };
        selected
            && !self.expired.get()
            && self.position(location, cx).is_some()
            && self.origin.project.upgrade().is_some_and(|project| {
                let project = project.read(cx);
                self.origin.current(project, cx)
                    && self.guards.iter().all(|guard| guard(cx))
                    && target.current(project, cx)
            })
    }

    /// Keep the original query and provider guards. Ordinary independent
    /// matches outside the chosen scope must not pin unrelated buffers.
    pub fn select(&self, locations: impl IntoIterator<Item = Location>, cx: &App) -> Option<Self> {
        self.checked(cx)?;
        let mut positions = HashSet::default();
        let mut targets = HashMap::default();
        let mut selected = Vec::new();
        for location in locations {
            let position = self.position(&location, cx)?;
            if positions.insert(position) {
                let target = self.targets.get(&position.0)?;
                targets.entry(position.0).or_insert_with(|| target.clone());
                selected.push(location);
            }
        }
        Some(Self {
            origin: self.origin.clone(),
            locations: selected.into(),
            targets: Rc::new(targets),
            positions: Rc::new(positions),
            guards: self.guards.clone(),
            omitted: self.omitted,
            incomplete_reason: self.incomplete_reason.clone(),
            expired: Rc::default(),
        })
    }

    pub fn with_guard(mut self, current: impl Fn(&App) -> bool + 'static) -> Self {
        self.expired = Rc::new(Cell::new(self.expired.get()));
        self.guards.push(Rc::new(current));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trusted_worktrees::{self, PathTrust};
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    async fn fixture(
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, Arc<FakeFs>, Entity<Buffer>, Entity<Buffer>) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let roots = [path!("/north/shop"), path!("/south/shop")];
        for root in roots {
            fs.insert_tree(
                root,
                json!({"lib.rs":"a(); a(); a();", "other.rs":"fn a() {}"}),
            )
            .await;
        }
        let project = Project::test(fs.clone(), roots.map(Path::new), cx).await;
        cx.update(|cx| {
            let owner = project.read(cx);
            let store = owner.worktree_store();
            let roots = owner
                .visible_worktrees(cx)
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect();
            TrustedWorktrees::try_get_global(cx)
                .expect("store")
                .update(cx, |trusted, cx| trusted.trust(&store, roots, cx));
        });
        let first = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/north/shop/lib.rs"), cx)
            })
            .await
            .expect("north");
        let second = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/south/shop/lib.rs"), cx)
            })
            .await
            .expect("south");
        cx.run_until_parked();
        (project, fs, first, second)
    }

    fn hit(buffer: &Entity<Buffer>, start: usize, cx: &TestAppContext) -> Location {
        let range = buffer.read_with(cx, |buffer, _| {
            buffer.anchor_after(start)..buffer.anchor_before(start + 1)
        });
        Location {
            buffer: buffer.clone(),
            range,
        }
    }

    #[gpui::test]
    async fn navigation_pinned_scope_keeps_only_selected_targets_and_required_evidence(
        cx: &mut TestAppContext,
    ) {
        let (project, _, first, second) = fixture(cx).await;
        let first_use = hit(&first, 0, cx);
        let second_use = hit(&first, 5, cx);
        let third_use = hit(&first, 10, cx);
        let other = hit(&second, 0, cx);
        let all = cx.update(|cx| {
            let query = NavigationQuery::capture(&project, &first, cx).expect("query");
            let results = query
                .resolve(
                    [
                        first_use.clone(),
                        first_use.clone(),
                        second_use.clone(),
                        other.clone(),
                    ],
                    cx,
                )
                .expect("reply");
            assert_eq!(results.checked(cx).expect("current").len(), 3);
            assert!(results.in_scope(&other, NavigationScope::Project, cx));
            assert!(!results.in_scope(&other, NavigationScope::Worktree, cx));
            assert!(results.in_scope(&second_use, NavigationScope::File, cx));
            assert!(
                !results.in_scope(&third_use, NavigationScope::Project, cx),
                "unverified range in an otherwise valid file"
            );
            assert!(results.select([third_use.clone()], cx).is_none());
            results
        });
        let selected = cx.update(|cx| all.select([second_use.clone()], cx).expect("subset"));
        let guard = Rc::new(Cell::new(true));
        let guarded = selected.clone().with_guard({
            let guard = guard.clone();
            move |_| guard.get()
        });
        second.update(cx, |buffer, cx| buffer.edit([(0..1, "b")], None, cx));
        cx.update(|cx| {
            assert!(!all.current(cx));
            assert_eq!(
                selected.checked(cx).expect("independent scope"),
                &[second_use]
            );
            guard.set(false);
            assert!(!guarded.current(cx));
            guard.set(true);
            assert!(!guarded.current(cx), "revoked evidence cannot revive");
            assert!(
                selected.current(cx),
                "a child guard must not poison the parent result"
            );
        });
    }

    #[gpui::test]
    async fn navigation_target_language_switch_invalidates_unchanged_offsets(
        cx: &mut TestAppContext,
    ) {
        let (project, _, source, target) = fixture(cx).await;
        let location = hit(&target, 0, cx);
        let query =
            cx.update(|cx| NavigationQuery::capture(&project, &source, cx).expect("sources"));
        let results = cx.update(|cx| query.resolve([location.clone()], cx).expect("result"));
        let previous = target.read_with(cx, |buffer, _| buffer.version());
        target.update(cx, |buffer, cx| {
            buffer.set_language(Some(language::rust_lang()), cx)
        });
        assert_eq!(target.read_with(cx, |buffer, _| buffer.version()), previous);
        assert!(
            !cx.update(|cx| results.current(cx)),
            "language identity changed without a text edit"
        );
        assert_eq!(
            cx.update(|cx| query
                .resolve([location], cx)
                .expect("partial reply")
                .omitted()),
            1
        );
    }

    #[gpui::test]
    async fn navigation_missing_target_at_reply_and_revocation_cannot_be_replayed(
        cx: &mut TestAppContext,
    ) {
        let (project, fs, first, second) = fixture(cx).await;
        let query = cx.update(|cx| NavigationQuery::capture(&project, &first, cx).expect("query"));
        fs.insert_file(path!("/north/shop/other.rs"), b"fn b() {}".to_vec())
            .await;
        cx.run_until_parked();
        let changed = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/north/shop/other.rs"), cx)
            })
            .await
            .expect("replacement");
        let target = hit(&changed, 3, cx);
        let local = hit(&first, 0, cx);
        let remote_root = hit(&second, 0, cx);
        let results = cx.update(|cx| {
            let results = query
                .resolve([target, local, remote_root], cx)
                .expect("partly verified");
            assert_eq!(results.omitted(), 1);
            assert_eq!(results.checked(cx).expect("two real roots").len(), 2);
            results
        });
        let root = second.read_with(cx, |buffer, cx| {
            buffer.file().expect("file").worktree_id(cx)
        });
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).expect("store");
            trust.update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(root)].into_iter().collect(),
                    cx,
                );
                trust.trust(
                    &store,
                    [PathTrust::Worktree(root)].into_iter().collect(),
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert!(!cx.update(|cx| results.current(cx)));
        let query = cx.update(|cx| NavigationQuery::capture(&project, &first, cx).expect("fresh"));
        first.update(cx, |buffer, cx| buffer.edit([(0..1, "b")], None, cx));
        assert!(!cx.update(|cx| query.current(cx)));
    }
}
