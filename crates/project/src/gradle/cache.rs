use super::*;
use crate::{
    Event,
    build_snapshot::{self, BuildSnapshot, MAX_ROWS, Owner, Publication, Restored, Tool},
};

pub(super) fn stage(owner: &Owner, model: &GradleProject) -> Result<Publication> {
    let store = owner.store(Tool::Gradle, &model.root)?;
    let proof = model.origin.proof(&store)?;
    let mut modules = Vec::with_capacity(model.modules.len());
    let mut remaining = MAX_ROWS;
    for module in &model.modules {
        let mut sources = Vec::new();
        for set in &module.source_sets {
            for (paths, resource) in [(&set.java, false), (&set.resources, true)] {
                for directory in paths {
                    ensure!(remaining > 0);
                    remaining -= 1;
                    sources.push(build_snapshot::Source {
                        directory: owner.relative(directory)?,
                        name: set.name.clone(),
                        test: set.test,
                        resource,
                    });
                }
            }
        }
        ensure!(remaining >= module.dependencies.len());
        remaining -= module.dependencies.len();
        let dependencies = module
            .dependencies
            .iter()
            .map(|edge| build_snapshot::Dependency {
                requested: edge.requested.clone(),
                selected: edge.selected.clone(),
                scope: edge.configuration.clone(),
                depth: edge.direct.then_some(0),
            })
            .collect();
        modules.push(build_snapshot::Module {
            name: module.name.clone(),
            id: module.path.clone(),
            build: module.build_path.clone(),
            directory: owner.relative(&module.directory)?,
            sources,
            dependencies,
        });
    }
    proof.stage(BuildSnapshot::new(modules))
}

pub struct GradleSnapshot {
    pub build: Restored,
    members: BTreeSet<PathBuf>,
}

impl GradleSnapshot {
    fn matching(scope: &Scope, owner: &Owner, anchor: &Path) -> Result<Vec<Arc<Self>>> {
        let mut keys = owner.saved_keys(Tool::Gradle)?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let nearest = runner::discover(anchor, scope)?;
        let member = owner.relative(&nearest)?;
        let mut roots = BTreeSet::from([nearest]);
        let mut controls = Vec::new();
        for file in scope.files.files(false, 0) {
            if file.is_private || file.is_external {
                continue;
            }
            let path = file.path.as_std_path();
            if !is_control(&path) {
                continue;
            }
            if file
                .path
                .file_name()
                .is_some_and(|name| runner::SETTINGS.contains(&name))
                && let Some(parent) = path.parent()
            {
                // A participating build may be a sibling of its owner.
                roots.insert(owner.worktree.join(parent));
            }
            controls.push(path.to_path_buf());
            ensure!(
                controls.len() <= build_snapshot::MAX_MODULES * 10,
                "{}",
                stale()
            );
        }
        let mut available = build_snapshot::RETAINED_LIMIT;
        let mut results = Vec::new();
        for root in roots {
            if keys.is_empty() {
                break;
            }
            let Some(store) = build_snapshot::optional(owner.store(Tool::Gradle, &root)) else {
                continue;
            };
            if !keys.remove(&store.key) {
                continue;
            }
            let mut members = BTreeSet::new();
            let Some(build) = store.restore(|inputs, snapshot| {
                members.extend(
                    snapshot
                        .modules
                        .iter()
                        .filter(|module| module.id == module.build)
                        .map(|module| module.directory.clone()),
                );
                members.contains(&member)
                    && controls.iter().all(|path| {
                        !path.ancestors().any(|dir| members.contains(dir))
                            || inputs.binary_search(path).is_ok()
                            || !scope.access.allows(&scope.worktree.join(path))
                    })
            }) else {
                continue;
            };
            // Dropping a single owner could silently disambiguate shared code.
            available = available.checked_sub(build.resident).context(stale())?;
            results.push(Arc::new(Self { build, members }));
        }
        Ok(results)
    }

    fn owns(&self, relative: &Path) -> bool {
        is_control(relative) && relative.ancestors().any(|dir| self.members.contains(dir))
    }

    pub fn invalidated(&self, event: &Event, project: &Project, cx: &App) -> bool {
        match event {
            Event::WorktreeUpdatedEntries(tree, changes) if *tree == self.build.tree => {
                changes.iter().any(|(path, _, change)| {
                    *change != PathChange::Loaded && self.owns(&path.as_std_path())
                })
            }
            Event::BufferEdited { buffer_id, .. } => {
                project.buffer_for_id(*buffer_id, cx).is_some_and(|buffer| {
                    buffer
                        .read(cx)
                        .file()
                        .and_then(|file| file.as_local())
                        .is_some_and(|file| {
                            file.abs_path(cx)
                                .strip_prefix(&self.build.worktree)
                                .is_ok_and(|relative| self.owns(relative))
                        })
                })
            }
            Event::WorktreeAdded(_)
            | Event::WorktreeRemoved(_)
            | Event::Closed
            | Event::RemoteIdChanged(_)
            | Event::WorktreePathsChanged { .. } => true,
            _ => false,
        }
    }
}

impl Project {
    /// Inspect a previous structure without resolving a launcher or creating a live Gradle project.
    pub(crate) fn gradle_snapshots(
        &mut self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Arc<GradleSnapshot>>> {
        let Ok(scope) = Scope::new(self, &anchor, cx) else {
            return Task::ready(Vec::new());
        };
        let Some(owner) = Owner::capture(self, scope.tree, cx) else {
            return Task::ready(Vec::new());
        };
        let scan = scope.files.scan_id();
        cx.spawn(async move |project, cx| {
            let (snapshots, owner, anchor) = cx
                .background_spawn(async move {
                    (
                        build_snapshot::optional(GradleSnapshot::matching(&scope, &owner, &anchor)),
                        owner,
                        anchor,
                    )
                })
                .await;
            let Some(snapshots) = snapshots else {
                return Vec::new();
            };
            let Some(project) = project.upgrade() else {
                return Vec::new();
            };
            project.read_with(cx, |project, cx| {
                if snapshots.is_empty() || !owner.current(project, cx) {
                    return Vec::new();
                }
                let Ok(now) = Scope::new(project, &anchor, cx) else {
                    return Vec::new();
                };
                if now.files.scan_id() != scan
                    || now.dirty.iter().any(|path| {
                        path.strip_prefix(&now.worktree)
                            .is_ok_and(|relative| snapshots.iter().any(|data| data.owns(relative)))
                    })
                {
                    return Vec::new();
                }
                snapshots
            })
        })
    }
}

#[derive(Clone)]
pub enum GradleStructure {
    Live(Arc<GradleProject>),
    Saved(Arc<GradleSnapshot>),
}

impl GradleStructure {
    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Live(current), Self::Live(model)) => Arc::ptr_eq(current, model),
            (Self::Saved(current), Self::Saved(data)) => Arc::ptr_eq(current, data),
            _ => false,
        }
    }

    pub fn root(&self) -> &Path {
        match self {
            Self::Live(model) => &model.root,
            Self::Saved(data) => &data.build.root,
        }
    }

    pub fn module(&self, index: usize) -> Option<(&str, &str)> {
        match self {
            Self::Live(model) => model
                .modules
                .get(index)
                .map(|module| (module.path.as_str(), module.build_path.as_str())),
            Self::Saved(data) => data
                .build
                .snapshot
                .modules
                .get(index)
                .map(|module| (module.id.as_str(), module.build.as_str())),
        }
    }

    pub fn included(&self) -> impl Iterator<Item = (&str, &Path)> {
        let (live, saved) = match self {
            Self::Live(model) => (model.included_builds.as_slice(), &[][..]),
            Self::Saved(data) => (&[][..], data.build.snapshot.modules.as_slice()),
        };
        live.iter()
            .map(|item| (item.path.as_str(), item.directory.as_path()))
            .chain(
                saved
                    .iter()
                    .filter(|item| item.build != ":" && item.build == item.id)
                    .map(|item| (item.build.as_str(), item.directory.as_path())),
            )
    }
}

impl GradleStructure {
    fn member_depth(&self, file: &Path) -> Option<usize> {
        file.ancestors()
            .find(|dir| match self {
                Self::Live(model) => {
                    model.root == *dir
                        || model
                            .included_builds
                            .iter()
                            .any(|member| member.directory == *dir)
                }
                Self::Saved(snapshot) => dir
                    .strip_prefix(&snapshot.build.worktree)
                    .is_ok_and(|relative| snapshot.members.contains(relative)),
            })
            .map(|dir| dir.components().count())
    }
}

impl Project {
    /// Resolve the owners for browsing only. Commands still require the exact
    /// live model as well as their own approval and input checks.
    pub fn gradle_navigation_roots(
        &mut self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Vec<GradleStructure>> {
        let restored = self.gradle_snapshots(anchor.clone(), cx);
        cx.spawn(async move |project, cx| {
            let saved = restored.await;
            let Some(project) = project.upgrade() else {
                return Vec::new();
            };
            project.read_with(cx, |project, cx| {
                let mut roots = BTreeMap::new();
                for data in saved {
                    if data.build.visibility_current(cx) {
                        roots.insert(data.build.root.clone(), GradleStructure::Saved(data));
                    }
                }
                for model in project.current_gradle_projects(cx) {
                    roots.insert(model.root.clone(), GradleStructure::Live(model));
                }
                let mut owners = Vec::new();
                let mut deepest = 0;
                for data in roots.into_values() {
                    let Some(depth) = data.member_depth(&anchor) else {
                        continue;
                    };
                    if depth < deepest {
                        continue;
                    }
                    if depth > deepest {
                        owners.clear();
                        deepest = depth;
                    }
                    owners.push(data);
                }
                owners
            })
        })
    }
}
