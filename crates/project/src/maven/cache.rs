use super::*;
use crate::build_snapshot::{
    self, BuildSnapshot, Dependency, MAX_MODULES, MAX_ROWS, Module, Owner, Proof, Publication,
    Restored, Source, Tool,
};
use anyhow::{Context as _, Result, ensure};

fn pom_directories(tree: &worktree::Snapshot) -> impl Iterator<Item = PathBuf> + '_ {
    tree.files(false, 0).filter_map(|entry| {
        if entry.is_external
            || entry.is_ignored
            || entry.is_private
            || entry.path.file_name() != Some("pom.xml")
            || entry.path.components().any(excluded_directory)
        {
            return None;
        }
        Some(tree.abs_path().join(entry.path.parent()?.as_std_path()))
    })
}

pub(super) fn discover(trees: Vec<worktree::Snapshot>) -> BTreeMap<PathBuf, WorktreeId> {
    let mut candidates = BTreeMap::new();
    for tree in trees {
        for directory in pom_directories(&tree) {
            candidates.insert(directory, tree.id());
        }
    }
    candidates
}

fn dirty(project: &Project, cx: &App) -> Vec<PathBuf> {
    project
        .opened_buffers(cx)
        .iter()
        .filter_map(|buffer| {
            let buffer = buffer.read(cx);
            if !buffer.is_dirty() && !buffer.has_conflict() {
                return None;
            }
            let path = buffer.file()?.as_local()?.abs_path(cx);
            path.file_name()?
                .to_str()
                .is_some_and(is_build_file)
                .then_some(path)
        })
        .collect()
}

pub(super) struct Capture {
    owner: Owner,
    files: worktree::Snapshot,
    root: PathBuf,
}

impl Capture {
    pub(super) fn new(
        project: &Project,
        files: worktree::Snapshot,
        root: &Path,
        cx: &App,
    ) -> Option<Self> {
        let owner = Owner::capture(project, files.id(), cx)?;
        if dirty(project, cx).iter().any(|file| file.starts_with(root)) {
            return None;
        }
        Some(Self {
            owner,
            files,
            root: root.to_path_buf(),
        })
    }

    pub(super) fn begin(self) -> Result<Proof> {
        let controls = [
            "pom.xml",
            "mvnw",
            "mvnw.cmd",
            ".mvn/maven.config",
            ".mvn/jvm.config",
            ".mvn/extensions.xml",
            ".mvn/wrapper/maven-wrapper.properties",
            ".mvn/wrapper/maven-wrapper.jar",
        ];
        let files = controls.iter().map(|file| self.root.join(file)).chain(
            pom_directories(&self.files)
                .filter(|directory| directory.starts_with(&self.root))
                .take(MAX_MODULES + 1)
                .map(|directory| directory.join("pom.xml")),
        );
        self.owner.store(Tool::Maven, &self.root)?.inputs(files)
    }
}

pub(super) fn stage(proof: Proof, directory: &Path, model: &MavenModel) -> Result<Publication> {
    let owner = proof.owner();
    let root = model.root_index(directory).context("Missing Maven root")?;
    ensure!(model.modules.len() <= MAX_MODULES);
    let mut modules = Vec::with_capacity(model.modules.len());
    let mut remaining = MAX_ROWS;
    for (index, module) in model.modules.iter().enumerate() {
        let path = if index == root {
            directory
        } else {
            module.directory().context("Missing Maven module")?
        };
        let mut sources = Vec::new();
        for (paths, test, resource) in [
            (module.source_directory.as_slice(), false, false),
            (module.test_source_directory.as_slice(), true, false),
            (module.resources.as_slice(), false, true),
            (module.test_resources.as_slice(), true, true),
        ] {
            for source in paths {
                ensure!(remaining > 0);
                remaining -= 1;
                sources.push(Source {
                    directory: owner.relative(source)?,
                    name: if test { "test" } else { "main" }.to_owned(),
                    resource,
                    test,
                });
            }
        }
        let mut dependencies = Vec::new();
        let mut pending = vec![(module.tree.iter(), 0u8)];
        while let Some((items, depth)) = pending.last_mut() {
            let Some(dependency) = items.next() else {
                pending.pop();
                continue;
            };
            ensure!(remaining > 0);
            remaining -= 1;
            dependencies.push(Dependency {
                requested: dependency.coordinate.clone(),
                selected: None,
                scope: dependency.scope.clone(),
                depth: Some(*depth),
            });
            if !dependency.children.is_empty() {
                let next = depth.checked_add(1).context("Maven dependency depth")?;
                pending.push((dependency.children.iter(), next));
            }
        }
        modules.push(Module {
            name: module.artifact_id.clone(),
            id: module.coordinate(),
            build: "Maven".to_owned(),
            directory: owner.relative(path)?,
            sources,
            dependencies,
        });
    }
    proof.stage(BuildSnapshot::new(modules))
}

// Discovery visits every reactor, including nested POMs. Bound the aggregate
// retained structure across roots and repeated scans of this workspace.
pub(super) struct Lookup {
    owner: Owner,
    roots: BTreeSet<PathBuf>,
    candidates: BTreeSet<PathBuf>,
}

impl Lookup {
    pub(super) fn read(self, mut available: usize) -> (Owner, Vec<Arc<Restored>>, usize) {
        let mut snapshots = Vec::new();
        let mut members = BTreeSet::new();
        let mut keys =
            build_snapshot::optional(self.owner.saved_keys(Tool::Maven)).unwrap_or_default();
        for root in &self.roots {
            if keys.is_empty() || available < size_of::<Restored>() {
                break;
            }
            if members.contains(root) {
                continue;
            }
            let Some(store) = build_snapshot::optional(self.owner.store(Tool::Maven, root)) else {
                continue;
            };
            if !keys.remove(&store.key) {
                continue;
            }
            if let Some(snapshot) = store.restore(|inputs, snapshot| {
                // A newly visible child was not present in the old digest.
                self.candidates
                    .range(root.clone()..)
                    .take_while(|path| path.starts_with(root))
                    .all(|directory| {
                        directory
                            .strip_prefix(&self.owner.worktree)
                            .is_ok_and(|relative| {
                                inputs.binary_search(&relative.join("pom.xml")).is_ok()
                            })
                    })
                    && snapshot.modules.iter().all(|module| {
                        self.candidates
                            .contains(&self.owner.worktree.join(&module.directory))
                    })
            }) {
                let Some(left) = available.checked_sub(snapshot.resident) else {
                    continue;
                };
                available = left;
                members.extend(
                    snapshot
                        .snapshot
                        .modules
                        .iter()
                        .map(|module| snapshot.worktree.join(&module.directory)),
                );
                snapshots.push(Arc::new(snapshot));
            }
        }
        (self.owner, snapshots, available)
    }
}

impl MavenProject {
    fn can_restore(&self) -> bool {
        self.status == MavenStatus::Discovered
            && !self.stale
            && self.model.is_none()
            && self.snapshot.is_none()
            && self.build.is_none()
            && self.revision == 0
    }
}

impl MavenStore {
    pub(super) fn available_memory(&self) -> usize {
        self.roots
            .values()
            .filter_map(|project| project.snapshot.as_ref())
            .fold(build_snapshot::RETAINED_LIMIT, |available, data| {
                available.saturating_sub(data.resident)
            })
    }

    pub(super) fn lookups(&self, cx: &App) -> Vec<Lookup> {
        let Some(project) = self.project.upgrade() else {
            return Vec::new();
        };
        if self.config.auto_import == Some(true) || !self.enabled || project.read(cx).fs().is_fake()
        {
            return Vec::new();
        }
        let project = project.read(cx);
        let mut groups = BTreeMap::<WorktreeId, Lookup>::new();
        let mut unavailable = BTreeSet::new();
        let covered = self
            .roots()
            .filter_map(|project| project.snapshot.as_ref())
            .flat_map(|data| {
                data.snapshot
                    .modules
                    .iter()
                    .map(|module| data.worktree.join(&module.directory))
            })
            .collect::<BTreeSet<_>>();
        for reactor in self.roots() {
            if reactor.can_restore()
                && !self.excluded(&reactor.directory)
                && !unavailable.contains(&reactor.worktree)
                && !covered.contains(&reactor.directory)
            {
                let group = match groups.entry(reactor.worktree) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let Some(owner) = Owner::capture(project, reactor.worktree, cx) else {
                            unavailable.insert(reactor.worktree);
                            continue;
                        };
                        entry.insert(Lookup {
                            owner,
                            roots: BTreeSet::new(),
                            candidates: BTreeSet::new(),
                        })
                    }
                };
                group.roots.insert(reactor.directory.clone());
            }
        }
        for reactor in self.roots.values() {
            if let Some(group) = groups.get_mut(&reactor.worktree)
                && !self.excluded(&reactor.directory)
            {
                group.candidates.insert(reactor.directory.clone());
            }
        }
        groups.into_values().collect()
    }

    pub(super) fn restore(
        &mut self,
        owner: Owner,
        snapshots: Vec<Arc<Restored>>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let project = project.read(cx);
        if !self.enabled
            || self.config.auto_import == Some(true)
            || snapshots.is_empty()
            || !owner.current(project, cx)
        {
            return;
        }
        let dirty = dirty(project, cx);
        for snapshot in snapshots {
            let directory = &snapshot.root;
            if !self.excluded(directory)
                && !self.members.contains(directory)
                && !dirty.iter().any(|file| file.starts_with(directory))
                && let Some(reactor) = self.roots.get_mut(directory)
                && reactor.worktree == owner.tree
                && reactor.can_restore()
            {
                reactor.needs_sync = true;
                reactor.snapshot = Some(snapshot.clone());
                // A child POM remains independently addressable until the live
                // model confirms aggregation. It must also wait for a sync.
                for module in &snapshot.snapshot.modules {
                    let path = owner.worktree.join(&module.directory);
                    if let Some(child) = self.roots.get_mut(&path)
                        && child.worktree == owner.tree
                        && child.model.is_none()
                    {
                        child.needs_sync = true;
                    }
                }
                cx.notify();
            }
        }
    }
}
