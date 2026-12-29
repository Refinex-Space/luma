use super::{Library, Module, ModuleKind, SourceKind, SourceRoot};
use crate::{
    Project, WorktreeId, gradle,
    java_project::{
        JavaModule, JavaOrigin, JavaProjectKind, JavaProjectSnapshot, JavaRootKind,
        JavaSemanticState,
    },
    maven::{self, MavenDependency, MavenModel, MavenModule, MavenStatus},
};
use gpui::App;
use settings::{SettingsFile, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct Imports {
    tree: WorktreeId,
    state: JavaSemanticState,
    jdt: Vec<Arc<JavaProjectSnapshot>>,
    excluded_maven: Vec<PathBuf>,
    reactors: Vec<Reactor>,
    builds: Vec<(Arc<gradle::GradleProject>, bool)>,
}

#[derive(Clone)]
struct Reactor {
    directory: PathBuf,
    revision: u64,
    model: Arc<MavenModel>,
    current: bool,
}

impl Reactor {
    fn member_directory<'a>(&'a self, member: &'a MavenModule) -> Option<&'a Path> {
        let directory = if self.model.modules.len() == 1 {
            self.directory.as_path()
        } else {
            member.directory()?
        };
        absolute(directory).then_some(directory)
    }
}

fn reactors<'a>(
    project: &'a Project,
    tree: WorktreeId,
    cx: &'a App,
) -> impl Iterator<Item = (&'a maven::MavenProject, &'a Arc<MavenModel>, bool)> {
    project.maven_store().into_iter().flat_map(move |store| {
        let store = store.read(cx);
        store.roots().filter_map(move |root| {
            if root.worktree != tree {
                return None;
            }
            let model = root.model.as_ref()?;
            let current = store.enabled()
                && !root.stale
                && !store.excluded(&root.directory)
                && matches!(
                    root.status,
                    MavenStatus::Ready | MavenStatus::Succeeded | MavenStatus::Running(_)
                );
            Some((root, model, current))
        })
    })
}

fn generated_directory(processor: &maven::MavenProcessing) -> Option<&Path> {
    if processor.incomplete || processor.proc_mode.as_deref() == Some("none") {
        return None;
    }
    processor.generated.as_deref().filter(|path| absolute(path))
}

pub(super) fn current_maven_generated(
    project: &Project,
    tree: WorktreeId,
    cx: &App,
    affected: impl Fn(&Path) -> bool,
) -> bool {
    // Avoid projecting libraries or taking a worktree snapshot on ordinary
    // writes. A POM location alone cannot turn a directory into a protected root.
    let mut candidates = BTreeSet::new();
    for (root, model, current) in reactors(project, tree, cx) {
        if !current {
            continue;
        }
        for member in &model.modules {
            for path in member
                .annotation_processing
                .iter()
                .filter_map(generated_directory)
            {
                if affected(path)
                    && let Some(directory) = member.directory()
                    && directory.starts_with(&root.directory)
                    && path != directory
                    && path.starts_with(directory)
                {
                    candidates.insert((directory, path));
                }
            }
        }
    }
    if candidates.is_empty() {
        return false;
    }
    let Some(input) = super::ProjectViewInput::capture(project, tree, cx) else {
        return false;
    };
    let modules = input.imports.modules();
    let excluded = input.imports.excluded_paths();
    candidates.into_iter().any(|(directory, path)| {
        if !input.relative(path).is_some_and(|entry| entry.is_dir())
            || !input
                .relative(&directory.join("pom.xml"))
                .is_some_and(|entry| entry.is_file())
            || path.ancestors().any(|part| excluded.contains(part))
        {
            return false;
        }
        let mut owners = modules
            .iter()
            .filter(|module| module.directory == directory);
        let Some(owner) = owners.next() else {
            return false;
        };
        if owner.kind != ModuleKind::Maven || owners.next().is_some() {
            return false;
        }
        let mut generated = false;
        for module in &modules {
            if module.directory.starts_with(path)
                || (module.directory != directory
                    && module.directory.starts_with(directory)
                    && path.starts_with(&module.directory))
            {
                return false;
            }
            for root in &module.roots {
                if !root.directory.starts_with(path) {
                    continue;
                }
                if generated
                    || !std::ptr::eq(module, owner)
                    || root.directory != path
                    || !root.generated
                {
                    return false;
                }
                generated = true;
            }
        }
        generated
    })
}

fn maven_exclusions<'a>(
    project: &Project,
    tree: WorktreeId,
    cx: &'a App,
) -> impl Iterator<Item = &'a PathBuf> {
    let root = project
        .worktree_for_id(tree, cx)
        .map(|tree| tree.read(cx).abs_path());
    // MavenStore is lazy. Its user-level exclusions also apply to a JDT
    // import captured before Maven has been opened for this project.
    cx.try_global::<SettingsStore>()
        .and_then(|store| store.get_content_for_file(SettingsFile::User))
        .and_then(|settings| settings.project.maven.as_ref())
        .into_iter()
        .flat_map(|settings| {
            settings
                .ignored_projects
                .iter()
                .chain(&settings.unlinked_projects)
                .flatten()
        })
        .filter(move |path| {
            absolute(path)
                && root
                    .as_deref()
                    .is_some_and(|root| root.starts_with(path) || path.starts_with(root))
        })
}

impl Imports {
    pub(super) fn capture(project: &Project, tree: WorktreeId, cx: &App) -> Self {
        let mut imports = Self {
            tree,
            state: project.java_semantic_state(tree, None),
            jdt: Vec::new(),
            excluded_maven: Vec::new(),
            reactors: Vec::new(),
            builds: Vec::new(),
        };
        if !project.is_local() || project.is_shared() {
            return imports;
        }
        imports.jdt = project
            .java_projects_for_worktree(tree)
            .filter_map(|(_, state)| state.snapshot().cloned())
            .collect();
        imports.excluded_maven = maven_exclusions(project, tree, cx).cloned().collect();
        imports.reactors = reactors(project, tree, cx)
            .map(|(root, model, current)| Reactor {
                directory: root.directory.clone(),
                revision: root.revision,
                model: model.clone(),
                current,
            })
            .collect();
        imports.builds = project
            .retained_gradle_projects(tree)
            .map(|build| (build.clone(), project.gradle_is_current(build, cx)))
            .collect();
        imports
    }

    pub(super) fn is_current(&self, project: &Project, tree: WorktreeId, cx: &App) -> bool {
        // Caching a source attachment replaces the JDT snapshot without changing the import version.
        self.tree == tree
            && project.is_local()
            && !project.is_shared()
            && self.state == project.java_semantic_state(tree, None)
            && self.jdt.iter().map(Arc::as_ptr).eq(project
                .java_projects_for_worktree(tree)
                .filter_map(|(_, state)| state.snapshot().map(Arc::as_ptr)))
            && self
                .excluded_maven
                .iter()
                .eq(maven_exclusions(project, tree, cx))
            && self
                .reactors
                .iter()
                .map(|reactor| {
                    (
                        &reactor.directory,
                        reactor.revision,
                        Arc::as_ptr(&reactor.model),
                        reactor.current,
                    )
                })
                .eq(reactors(project, tree, cx).map(|(root, model, current)| {
                    (&root.directory, root.revision, Arc::as_ptr(model), current)
                }))
            && self
                .builds
                .iter()
                .map(|(model, current)| (Arc::as_ptr(model), *current))
                .eq(project
                    .retained_gradle_projects(tree)
                    .map(|model| (Arc::as_ptr(model), project.gradle_is_current(model, cx))))
    }

    fn maven_excluded(&self, directory: &Path) -> bool {
        self.excluded_maven
            .iter()
            .any(|path| directory.starts_with(path))
    }

    pub(super) fn modules(&self) -> Vec<Module> {
        let mut modules = BTreeMap::<_, Vec<Module>>::new();
        for reactor in self.reactors.iter().filter(|reactor| reactor.current) {
            let members = reactor
                .model
                .modules
                .iter()
                .map(MavenModule::coordinate)
                .collect::<BTreeSet<_>>();
            for module in &reactor.model.modules {
                let Some(directory) = reactor.member_directory(module) else {
                    continue;
                };
                if self.maven_excluded(directory) {
                    continue;
                }
                modules
                    .entry((directory.to_owned(), ModuleKind::Maven))
                    .or_default()
                    .push(maven_module(directory, module, &members));
            }
        }
        for (build, current) in &self.builds {
            if !*current {
                continue;
            }
            for module in &build.modules {
                modules
                    .entry((module.directory.clone(), ModuleKind::Gradle))
                    .or_default()
                    .push(gradle_module(module, build));
            }
        }
        if matches!(self.state, JavaSemanticState::Ready(_))
            && let [snapshot] = self.jdt.as_slice()
        {
            for java in snapshot.modules() {
                if java.kind == JavaProjectKind::Maven && self.maven_excluded(&java.directory) {
                    continue;
                }
                let Some(mut java) = java_module(java) else {
                    continue;
                };
                let candidates = modules
                    .entry((java.directory.clone(), java.kind))
                    .or_default();
                if let [module] = candidates.as_mut_slice() {
                    // An explicit build role can complete a JDT entry with an unknown purpose.
                    // Keep disagreements and multiple owners for the caller's ambiguity checks.
                    java.roots.retain(|source| {
                        !module.roots.iter().any(|role| {
                            role.directory == source.directory
                                && role.test == source.test
                                && role.generated == source.generated
                                && (source.kind == SourceKind::Unknown || role.kind == source.kind)
                                && (source.source_set.is_none()
                                    || role.source_set == source.source_set)
                        })
                    });
                    module.roots.extend(java.roots);
                    module.libraries.extend(java.libraries);
                } else {
                    candidates.push(java);
                }
            }
        }
        modules
            .into_values()
            .flatten()
            .map(|mut module| {
                module.roots.sort_unstable();
                module.roots.dedup();
                module.libraries.sort_unstable();
                module.libraries.dedup();
                module
            })
            .collect()
    }

    /// JDT's Maven and Gradle classpaths include resources in CPE_SOURCE.
    /// The imported Java model must agree on a unique owner before a Java
    /// file can be shown as a package member without a separate build import.
    pub(super) fn java_package_root(&self, module: &Path, source: &SourceRoot) -> bool {
        let [snapshot] = self.jdt.as_slice() else {
            return false;
        };
        matches!(self.state, JavaSemanticState::Ready(_))
            && snapshot
                .source_ownership(&source.directory)
                .is_some_and(|(owner, root)| {
                    owner.directory == module
                        && root.is_some_and(|root| {
                            root.path == source.directory
                                && root.kind_origin == JavaOrigin::Convention
                                && root.generated.is_none()
                                && root.test == source.test
                                && root.source_set == source.source_set
                        })
                })
    }

    pub(super) fn excluded_paths(&self) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        let mut exclude = |path: &Path| {
            if absolute(path) {
                paths.insert(path.to_owned());
            }
        };
        let ready = matches!(self.state, JavaSemanticState::Ready(_)) && self.jdt.len() == 1;
        for module in self.jdt.iter().flat_map(|snapshot| snapshot.modules()) {
            if ready {
                for path in java_artifacts(module) {
                    exclude(path);
                }
            }
            if module.kind == JavaProjectKind::Maven && self.maven_excluded(&module.directory) {
                exclude(&module.directory);
                for source in &module.roots {
                    exclude(&source.path);
                }
            }
        }
        for reactor in &self.reactors {
            for module in &reactor.model.modules {
                if reactor.current {
                    for path in module
                        .output_directory
                        .iter()
                        .chain(&module.test_output_directory)
                    {
                        exclude(path);
                    }
                }
                // Filtering out the member alone would silently assign a
                // shared source root to the remaining consumer.
                if let Some(directory) = reactor.member_directory(module)
                    && self.maven_excluded(directory)
                {
                    exclude(directory);
                    for path in maven_sources(module) {
                        exclude(path);
                    }
                }
            }
        }
        for (build, current) in &self.builds {
            if *current {
                for set in build.modules.iter().flat_map(|module| &module.source_sets) {
                    for path in &set.classes {
                        exclude(path);
                    }
                }
            }
        }
        paths
    }

    // A discarded import stops a file from falling back to an enclosing
    // JVM module. It cannot hide a fresh owner at or below the same path.
    pub(super) fn fallback_boundaries(&self) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        let mut boundary = |path: &Path| {
            if absolute(path) {
                paths.insert(path.to_owned());
            }
        };
        let ready = matches!(self.state, JavaSemanticState::Ready(_)) && self.jdt.len() == 1;
        for module in self.jdt.iter().flat_map(|snapshot| snapshot.modules()) {
            if !ready || module.kind == JavaProjectKind::Container {
                boundary(&module.directory);
                for path in java_artifacts(module) {
                    boundary(path);
                }
                for source in &module.roots {
                    boundary(&source.path);
                }
            } else if module.kind == JavaProjectKind::Maven {
                for source in &module.roots {
                    if source.generated == Some(JavaOrigin::Build) {
                        boundary(&source.path);
                    }
                }
            }
        }
        for reactor in &self.reactors {
            for module in &reactor.model.modules {
                let directory = reactor.member_directory(module);
                if !reactor.current || directory.is_none() {
                    if let Some(path) = directory {
                        boundary(path);
                    }
                    for path in maven_sources(module)
                        .chain(&module.output_directory)
                        .chain(&module.test_output_directory)
                    {
                        boundary(path);
                    }
                } else {
                    for processor in &module.annotation_processing {
                        if (processor.incomplete || processor.proc_mode.as_deref() == Some("none"))
                            && let Some(path) = &processor.generated
                        {
                            boundary(path);
                        }
                    }
                }
            }
        }
        for (build, current) in &self.builds {
            if !*current {
                for module in &build.modules {
                    boundary(&module.directory);
                    for set in &module.source_sets {
                        for path in set.java.iter().chain(&set.resources).chain(&set.classes) {
                            boundary(path);
                        }
                    }
                }
            }
        }
        paths
    }
}

fn java_artifacts(module: &JavaModule) -> impl Iterator<Item = &PathBuf> {
    module
        .output
        .iter()
        .chain(
            module
                .roots
                .iter()
                .filter_map(|source| source.output.as_ref()),
        )
        .chain(
            module
                .libraries
                .iter()
                .flat_map(|library| std::iter::once(&library.binary).chain(&library.sources)),
        )
}

fn maven_sources(module: &MavenModule) -> impl Iterator<Item = &PathBuf> {
    module
        .source_directory
        .iter()
        .chain(&module.test_source_directory)
        .chain(&module.resources)
        .chain(&module.test_resources)
        .chain(
            module
                .annotation_processing
                .iter()
                .filter_map(|processor| processor.generated.as_ref()),
        )
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn java_module(module: &JavaModule) -> Option<Module> {
    let kind = match module.kind {
        JavaProjectKind::Maven => ModuleKind::Maven,
        JavaProjectKind::Gradle => ModuleKind::Gradle,
        JavaProjectKind::Plain | JavaProjectKind::Eclipse => ModuleKind::Java,
        JavaProjectKind::Container => return None,
    };
    let mut roots = Vec::new();
    for source in &module.roots {
        // A failed Maven sync intentionally keeps the old processor output write-protected.
        // Only the current reactor below can establish that it still belongs to this module.
        if kind == ModuleKind::Maven && source.generated == Some(JavaOrigin::Build) {
            continue;
        }
        let kind = match (source.kind_origin, source.kind) {
            (JavaOrigin::Jdt | JavaOrigin::Build, JavaRootKind::Source) => SourceKind::Code,
            (JavaOrigin::Jdt | JavaOrigin::Build, JavaRootKind::Resource) => SourceKind::Resource,
            _ => SourceKind::Unknown,
        };
        roots.push(SourceRoot {
            directory: source.path.clone(),
            kind,
            test: source.test,
            generated: matches!(source.generated, Some(JavaOrigin::Jdt | JavaOrigin::Build)),
            source_set: source.source_set.clone(),
        });
    }
    let libraries = module
        .libraries
        .iter()
        .filter_map(|library| {
            Some(Library {
                name: library.binary.file_name()?.to_string_lossy().into_owned(),
                binary: Some(library.binary.clone()),
                sources: library.sources.clone(),
                scope: library.scope.clone(),
                test: library.test || library.scope.as_deref() == Some("test"),
            })
        })
        .collect();
    Some(Module {
        directory: module.directory.clone(),
        name: module.name.clone().unwrap_or_else(|| {
            module
                .directory
                .file_name()
                .unwrap_or(module.directory.as_os_str())
                .to_string_lossy()
                .into_owned()
        }),
        kind,
        manifest: None,
        roots,
        libraries,
    })
}

fn dependency(coordinate: &str, scope: &str, test: bool) -> Option<Library> {
    maven::graph::key(coordinate)?;
    Some(Library {
        name: coordinate.to_owned(),
        binary: None,
        sources: None,
        scope: Some(scope.to_owned()),
        test,
    })
}

fn maven_module(directory: &Path, module: &MavenModule, members: &BTreeSet<String>) -> Module {
    let mut roots = Vec::new();
    for (test, source, resources) in [
        (false, &module.source_directory, &module.resources),
        (true, &module.test_source_directory, &module.test_resources),
    ] {
        for (kind, path) in source
            .iter()
            .map(|path| (SourceKind::Code, path))
            .chain(resources.iter().map(|path| (SourceKind::Resource, path)))
        {
            if absolute(path) {
                roots.push(SourceRoot {
                    directory: path.clone(),
                    kind,
                    test,
                    generated: false,
                    source_set: None,
                });
            }
        }
    }
    for processor in &module.annotation_processing {
        if let Some(path) = generated_directory(processor) {
            roots.push(SourceRoot {
                directory: path.to_owned(),
                kind: SourceKind::Code,
                test: processor.test,
                generated: true,
                source_set: Some(if processor.test { "test" } else { "main" }.to_owned()),
            });
        }
    }
    let dependencies = if module.tree.is_empty() {
        &module.dependencies
    } else {
        &module.tree
    };
    let mut pending: Vec<&MavenDependency> = dependencies.iter().collect();
    let mut libraries = Vec::new();
    while let Some(edge) = pending.pop() {
        pending.extend(&edge.children);
        if !members.contains(&edge.coordinate)
            && let Some(library) = dependency(&edge.coordinate, &edge.scope, edge.scope == "test")
        {
            libraries.push(library);
        }
    }
    Module {
        directory: directory.to_owned(),
        name: module.artifact_id.clone(),
        kind: ModuleKind::Maven,
        manifest: Some(directory.join("pom.xml")),
        roots,
        libraries,
    }
}

fn gradle_module(module: &gradle::Module, build: &gradle::GradleProject) -> Module {
    let mut roots = Vec::new();
    for set in &module.source_sets {
        for (kind, paths) in [
            (SourceKind::Code, &set.java),
            (SourceKind::Resource, &set.resources),
        ] {
            roots.extend(paths.iter().map(|path| SourceRoot {
                directory: path.clone(),
                kind,
                test: set.test,
                generated: false,
                source_set: Some(set.name.clone()),
            }));
        }
    }
    let libraries = module
        .dependencies
        .iter()
        .filter(|edge| !edge.unresolved && edge.project.is_none())
        .filter_map(|edge| dependency(edge.selected.as_deref()?, &edge.scope, edge.test))
        .collect();
    Module {
        directory: module.directory.clone(),
        name: module.name.clone(),
        kind: ModuleKind::Gradle,
        manifest: module.build_file.clone().or_else(|| {
            build
                .settings_file
                .clone()
                .filter(|_| module.directory == build.root)
        }),
        roots,
        libraries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{BorrowAppContext as _, Entity, TestAppContext};
    use lsp::{FakeLanguageServer, LanguageServer, LanguageServerBinary, LanguageServerId};
    use serde_json::{Value, json};
    use settings::SettingsStore;
    use std::time::Duration;

    async fn project(
        root: &Path,
        files: Value,
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, WorktreeId) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root, files).await;
        let project = Project::test(fs, [root], cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("one worktree")
                .read(cx)
                .id()
        });
        (project, tree)
    }

    fn attach(
        project: &Entity<Project>,
        tree: WorktreeId,
        root: &Path,
        id: usize,
        cx: &mut TestAppContext,
    ) -> (Arc<LanguageServer>, FakeLanguageServer) {
        attach_modules(project, tree, root, None, id, cx)
    }

    fn attach_modules(
        project: &Entity<Project>,
        tree: WorktreeId,
        root: &Path,
        child: Option<&Path>,
        id: usize,
        cx: &mut TestAppContext,
    ) -> (Arc<LanguageServer>, FakeLanguageServer) {
        let (client, server) = FakeLanguageServer::new(
            LanguageServerId(id),
            LanguageServerBinary {
                path: "jdtls".into(),
                arguments: Vec::new(),
                env: None,
            },
            "jdtls".to_owned(),
            Default::default(),
            &mut cx.to_async(),
        );
        let projects = std::iter::once(root)
            .chain(child)
            .map(|path| {
                (
                    url::Url::from_directory_path(path)
                        .expect("project URL")
                        .to_string(),
                    path.to_owned(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let root = root.to_owned();
        server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(move |request, _| {
            let root = request.arguments.first()
                .and_then(Value::as_str)
                .and_then(|uri| projects.get(uri))
                .unwrap_or(&root);
            let response = match request.command.as_str() {
                "java.project.getAll" => json!(projects.keys().collect::<Vec<_>>()),
                "java.project.listSourcePaths" => json!({"status":true,"data":[{"path":root.join("src/main/java"), "projectName":"jdt-core"}]}),
                "java.project.getSettings" => json!({
                    "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature","org.eclipse.m2e.core.maven2Nature"],
                    "org.eclipse.jdt.ls.core.outputPath":root.join("classes"),
                    "org.eclipse.jdt.ls.core.classpathEntries":[
                        {"kind":3,"path":root.join("src/main/java")},
                        {"kind":3,"path":root.join("src/test/java"),"output":root.join("test-classes"),"attributes":{"test":"true"}},
                        {"kind":3,"path":root.join("extra/resources")},
                        {"kind":3,"path":root.join("apt"),"attributes":{"m2e-apt":"true"}},
                        {"kind":3,"path":root.join("conflict"),"attributes":{"test":"true"}},
                        {"kind":3,"path":root.join("conflict")},
                        {"kind":1,"path":root.join("other/classes.jar")},
                        {"kind":1,"path":root.join("other/classes.jar")},
                        {"kind":1,"path":root.join("lib/classes.jar"),"attributes":{"maven.scope":"test","test":"true"}}
                    ]
                }),
                "java.project.resolveSourceAttachment" => json!({"attributes":{
                    "jarPath":root.join("lib/classes.jar"),"sourceAttachmentPath":root.join("lib/sources.jar")
                }}),
                unexpected => panic!("unexpected command {unexpected}"),
            };
            async move { Ok(Some(response)) }
        });
        let client = Arc::new(client);
        project.update(cx, |project, cx| {
            project.attach_java_project(tree, client.clone(), cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        (client, server)
    }

    #[gpui::test]
    async fn jdt_observes_cached_attachments_and_requires_a_unique_ready_session(
        cx: &mut TestAppContext,
    ) {
        let root = Path::new(util::path!("/workspace"));
        let (project, tree) = project(root, json!({"pom.xml":""}), cx).await;
        let (first, _peer) = attach(&project, tree, root, 1, cx);
        let capture = |cx: &mut TestAppContext| {
            project.read_with(cx, |project, cx| Imports::capture(project, tree, cx))
        };
        let initial = capture(cx);
        let modules = initial.modules();
        let [module] = modules.as_slice() else {
            panic!("expected a single JDT module")
        };
        assert_eq!(module.name, "jdt-core");
        assert_eq!(module.kind, ModuleKind::Maven);
        assert_eq!(
            module
                .roots
                .iter()
                .filter(|source| source.directory == root.join("conflict"))
                .count(),
            2
        );
        assert!(
            module
                .roots
                .iter()
                .any(|source| source.directory == root.join("extra/resources")
                    && source.kind == SourceKind::Unknown)
        );
        assert!(
            module
                .roots
                .iter()
                .any(|source| source.directory == root.join("apt") && source.generated)
        );
        assert_eq!(module.libraries.len(), 2);
        let library = module
            .libraries
            .iter()
            .find(|library| library.binary == Some(root.join("lib/classes.jar")))
            .expect("test library");
        assert_eq!(library.name, "classes.jar");
        assert!(library.test && library.sources.is_none());
        assert_eq!(library.scope.as_deref(), Some("test"));
        project
            .update(cx, |project, cx| {
                project.resolve_java_class(
                    tree,
                    root.into(),
                    "jdt://contents/classes.jar/example/Type.class".into(),
                    cx,
                )
            })
            .await
            .expect("attachment");
        assert!(!project.read_with(cx, |project, cx| initial.is_current(project, tree, cx)));
        let attached = capture(cx);
        let attached_modules = attached.modules();
        let libraries = attached_modules
            .iter()
            .flat_map(|module| &module.libraries)
            .filter(|library| library.sources.is_some())
            .collect::<Vec<_>>();
        let [library] = libraries.as_slice() else {
            panic!("only one binary acquired matching sources")
        };
        assert_eq!(library.binary, Some(root.join("lib/classes.jar")));
        assert_eq!(library.sources, Some(root.join("lib/sources.jar")));
        let excluded = attached.excluded_paths();
        for path in [
            "classes",
            "test-classes",
            "lib/classes.jar",
            "lib/sources.jar",
        ] {
            assert!(excluded.contains(&root.join(path)), "{path}");
        }
        let (_second, _other) = attach(&project, tree, root, 2, cx);
        assert!(capture(cx).modules().is_empty());
        assert!(!project.read_with(cx, |project, cx| attached.is_current(project, tree, cx)));
        project.update(cx, |project, _| {
            project.java_projects.remove_server(first.server_id())
        });
        assert_eq!(capture(cx).modules().len(), 1);
        assert!(!project.read_with(cx, |project, cx| initial.is_current(project, tree, cx)));
    }

    #[gpui::test]
    async fn loading_jdt_retains_the_old_snapshot_only_for_inspection(cx: &mut TestAppContext) {
        let root = Path::new(util::path!("/workspace"));
        let (project, tree) = project(root, json!({"pom.xml":""}), cx).await;
        let (_client, _peer) = attach(&project, tree, root, 1, cx);
        let ready = project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        let background = Arc::new(ready.clone());
        let modules = cx
            .executor()
            .spawn(async move { background.modules() })
            .await;
        assert_eq!(modules.len(), 1);
        project.update(cx, |project, cx| {
            assert!(project.maven_store().is_none());
            project.refresh_java_project(tree, cx);
            assert_eq!(
                project.java_semantic_state(tree, None),
                JavaSemanticState::Loading
            );
            assert!(
                project
                    .java_project(tree)
                    .and_then(|state| state.snapshot())
                    .is_some()
            );
            assert!(!ready.is_current(project, tree, cx));
            let loading = Imports::capture(project, tree, cx);
            assert!(loading.modules().is_empty());
            assert!(
                loading
                    .fallback_boundaries()
                    .contains(&root.join("src/main/java"))
            );
        });
    }

    #[gpui::test]
    async fn maven_supplies_both_package_roots_but_a_stale_import_cannot_certify_them(
        cx: &mut TestAppContext,
    ) {
        let root = Path::new(util::path!("/workspace"));
        let files = json!({
            "pom.xml":"",
            "src":{"main":{"java":{"sample":{}}},"test":{"java":{"sample":{}}}}
        });
        let (project, tree) = project(root, files, cx).await;
        let store = project.update(cx, |project, cx| project.maven(cx));
        let (_client, _peer) = attach(&project, tree, root, 1, cx);
        let base = root.display();
        let effective = format!(
            r#"<project><groupId>example</groupId><artifactId>core</artifactId><version>1</version>
            <dependencies><dependency><groupId>example</groupId><artifactId>api</artifactId><version>2</version><scope>test</scope></dependency></dependencies>
            <build><sourceDirectory>{base}/src/main/java</sourceDirectory><testSourceDirectory>{base}/src/test/java</testSourceDirectory>
            <outputDirectory>{base}/bin</outputDirectory><testOutputDirectory>{base}/test-bin</testOutputDirectory>
            <resources>
            <resource><directory>{base}/extra/resources</directory></resource>
            <resource><directory>{base}/../escaped</directory></resource>
            <resource><directory>relative/resources</directory></resource>
            </resources>
            <testResources><testResource><directory>{base}/conflict</directory></testResource></testResources>
            <plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version>
            <configuration><generatedSourcesDirectory>{base}/derived</generatedSourcesDirectory></configuration>
            </plugin></plugins></build></project>"#
        );
        project
            .update(cx, |project, cx| {
                project.apply_processing_fixture(tree, &effective, cx)
            })
            .expect("effective POM");
        cx.run_until_parked();
        let imports = project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        let modules = imports.modules();
        let [module] = modules.as_slice() else {
            panic!("expected merged JDT and Maven module")
        };
        assert_eq!(module.name, "core");
        assert_eq!(module.manifest, Some(root.join("pom.xml")));
        assert!(
            module
                .roots
                .iter()
                .all(|source| source.directory.starts_with(root)
                    && !source.directory.ends_with("escaped"))
        );
        let conflict = module
            .roots
            .iter()
            .filter(|source| source.directory == root.join("conflict"))
            .map(|source| (source.test, source.kind))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            conflict,
            BTreeSet::from([(true, SourceKind::Resource), (false, SourceKind::Unknown)])
        );
        let packages = project.read_with(cx, |project, _| {
            project
                .java_project(tree)
                .and_then(|state| state.snapshot())
                .expect("JDT import")
                .package_directories(root, "sample")
        });
        for (directory, test) in [("src/main/java", false), ("src/test/java", true)] {
            let roots = module
                .roots
                .iter()
                .filter(|source| source.directory == root.join(directory))
                .collect::<Vec<_>>();
            let [source] = roots.as_slice() else {
                panic!("expected exactly one root for {directory}")
            };
            assert_eq!(source.test, test);
            assert_eq!(source.kind, SourceKind::Code);
            assert!(packages.contains(&source.directory.join("sample")));
        }
        assert!(
            module
                .roots
                .iter()
                .any(|source| source.directory == root.join("extra/resources")
                    && source.kind == SourceKind::Resource)
        );
        assert!(
            module
                .roots
                .iter()
                .any(|source| source.directory == root.join("derived") && source.generated)
        );
        assert!(
            module
                .libraries
                .iter()
                .any(|library| library.name == "example:api:2"
                    && library.test
                    && library.binary.is_none())
        );
        store.update(cx, |store, cx| store.fail_processing_fixture(root, cx));
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert!(
                project.is_generated_java(&root.join("derived/sample/Mapper.java")),
                "the write guard still holds the previous output"
            );
            assert!(!imports.is_current(project, tree, cx));
            let stale = Imports::capture(project, tree, cx);
            let current = stale.modules();
            let [module] = current.as_slice() else {
                panic!("expected only JDT")
            };
            assert_eq!(module.name, "jdt-core");
            assert!(
                !module
                    .roots
                    .iter()
                    .any(|source| source.directory == root.join("derived"))
            );
            assert!(
                !module
                    .libraries
                    .iter()
                    .any(|library| library.name == "example:api:2")
            );
            let boundaries = stale.fallback_boundaries();
            for path in ["derived", "bin", "test-bin"] {
                assert!(boundaries.contains(&root.join(path)), "{path}");
            }
            let excluded = stale.excluded_paths();
            assert!(!excluded.contains(root));
            assert!(!excluded.contains(&root.join("src/main/java")));
        });
    }

    #[gpui::test]
    async fn maven_exclusions_also_invalidate_jdt_before_the_maven_tool_window_opens(
        cx: &mut TestAppContext,
    ) {
        let root = Path::new(util::path!("/workspace"));
        let (project, tree) = project(root, json!({"pom.xml":""}), cx).await;
        let (_client, _peer) = attach(&project, tree, root, 1, cx);
        let before = project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        assert_eq!(before.modules().len(), 1);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        &json!({"maven":{"ignored_projects":[root]}}).to_string(),
                        cx,
                    )
                    .result()
                    .expect("settings");
            });
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert!(project.maven_store().is_none());
            assert_eq!(before.state, project.java_semantic_state(tree, None));
            assert!(!before.is_current(project, tree, cx));
            let ignored = Imports::capture(project, tree, cx);
            assert!(ignored.modules().is_empty());
            assert!(ignored.excluded_paths().contains(root));
        });
    }

    #[gpui::test]
    async fn excluded_maven_members_cannot_return_through_jdt_or_a_shared_source_root(
        cx: &mut TestAppContext,
    ) {
        let root = Path::new(util::path!("/workspace"));
        let child = root.join("child");
        let shared = root.join("src/main/java");
        let (project, tree) = project(root, json!({"pom.xml":"","child":{"pom.xml":""}}), cx).await;
        let store = project.update(cx, |project, cx| project.maven(cx));
        let (_client, _peer) = attach_modules(&project, tree, root, Some(&child), 1, cx);
        let effective = format!(
            r#"<project><groupId>example</groupId><artifactId>parent</artifactId><version>1</version>
            <modules><module>child</module></modules>
            <build><sourceDirectory>{}</sourceDirectory></build></project>"#,
            shared.display()
        );
        project
            .update(cx, |project, cx| {
                project.apply_processing_fixture(tree, &effective, cx)
            })
            .expect("parent effective POM");
        cx.run_until_parked();
        let configure = |settings: Value, cx: &mut TestAppContext| {
            cx.update(|cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store
                        .set_user_settings(&settings.to_string(), cx)
                        .result()
                        .expect("settings");
                });
            });
            cx.run_until_parked();
        };
        let capture = |cx: &mut TestAppContext| {
            project.read_with(cx, |project, cx| Imports::capture(project, tree, cx))
        };
        for field in ["unlinked_projects", "ignored_projects"] {
            let before = capture(cx);
            assert_eq!(before.modules().len(), 2);
            configure(json!({"maven":{(field):[child]}}), cx);
            assert!(store.read_with(cx, |store, _| store.excluded(&child)));
            let current = capture(cx);
            assert_eq!(current.reactors.len(), 1);
            assert!(
                !project.read_with(cx, |project, cx| before.is_current(project, tree, cx)),
                "{field}"
            );
            assert!(
                current
                    .modules()
                    .iter()
                    .all(|module| module.directory != child)
            );

            // The Maven fixture API imports one project at a time. Populate
            // the captured reactor with the child it declared, leaving the
            // store and its currentness checks independent of this fixture.
            let mut reactor = current.clone();
            let [parent] = reactor.reactors.as_mut_slice() else {
                panic!("expected one parent reactor")
            };
            let model = Arc::make_mut(&mut parent.model);
            let mut member = model.modules.first().expect("parent").clone();
            member.artifact_id = "child".into();
            member.modules.clear();
            member.source_directory = Some(child.join("src/main/java"));
            member.resources.push(shared.clone());
            member.output_directory = Some(child.join("target/classes"));
            model.modules.push(member);
            let modules = reactor.modules();
            assert_eq!(modules.len(), 1);
            assert_eq!(modules.first().expect("parent").directory, root);
            let excluded = reactor.excluded_paths();
            assert!(excluded.contains(&child) && excluded.contains(&shared));
            assert!(excluded.contains(&child.join("target/classes")));
            configure(json!({}), cx);
            assert!(!project.read_with(cx, |project, cx| current.is_current(project, tree, cx)));
        }
    }

    #[gpui::test]
    async fn gradle_keeps_distinct_owners_and_conflicting_source_sets(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join("jvm-project-view");
        let (project, tree) = project(&root, json!({"settings.gradle":""}), cx).await;
        let before = project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        assert!(before.modules().is_empty());
        let shared = root.join("shared");
        let module = |path: &str, name: &str, directory: &Path| {
            json!({
                "path":path,"name":name,"directory":directory,"incomplete":false,
                "parent":(path != ":").then_some(":"),"buildFile":directory.join("build.gradle"),
                "catalogs":[],"tasks":[],
                "sourceSets":[
                    {"name":"main","test":false,"java":[directory.join("code"),shared],"resources":[directory.join("assets")],"classes":[root.join("left/code/vendor")]},
                    {"name":"checks","test":true,"java":[directory.join("spec"),shared],"resources":[],"classes":[]}
                ],
                "dependencies":[
                    {"sourceSet":"checks","configuration":"checksCompileClasspath","scope":"compile","test":true,
                     "direct":true,"from":path,"requested":"example:api:1","selected":"example:api:2","unresolved":false},
                    {"sourceSet":"main","configuration":"compileClasspath","scope":"compile","test":false,
                     "direct":true,"from":path,"requested":":left","project":":left","selected":":left","unresolved":false},
                    {"sourceSet":"main","configuration":"compileClasspath","scope":"compile","test":false,
                     "direct":true,"from":path,"requested":"example:missing:1","unresolved":true}
                ]
            })
        };
        let report = serde_json::to_vec(&json!({
            "schema":1,"gradleVersion":"8.14","jvmHome":root.join("jdk"),"jvmVersion":21,"incomplete":false,
            "modules":[module(":","workspace",&root),module(":left","core",&root.join("left")),module(":right","core",&root.join("right"))]
        })).expect("report");
        let install = |cx: &mut TestAppContext| {
            project
                .update(cx, |project, cx| {
                    project.set_gradle_project_for_test(tree, root.clone(), &report, cx)
                })
                .expect("Gradle import");
        };
        install(cx);
        let imports = project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        let modules = imports.modules();
        assert_eq!(modules.len(), 3);
        assert!(
            imports
                .excluded_paths()
                .contains(&root.join("left/code/vendor"))
        );
        for relative in ["left", "right"] {
            let directory = root.join(relative);
            let module = modules
                .iter()
                .find(|module| module.directory == directory)
                .expect("distinct directory");
            assert_eq!(module.name, "core");
            assert_eq!(module.kind, ModuleKind::Gradle);
            assert_eq!(module.manifest, Some(directory.join("build.gradle")));
            assert_eq!(
                module
                    .roots
                    .iter()
                    .filter(|source| source.directory == shared)
                    .count(),
                2
            );
            assert!(module.roots.iter().any(|source| source.directory == shared
                && source.test
                && source.source_set.as_deref() == Some("checks")));
            assert!(
                module
                    .roots
                    .iter()
                    .any(|source| source.directory == directory.join("assets")
                        && source.kind == SourceKind::Resource)
            );
            assert_eq!(module.libraries.len(), 1);
            let library = module.libraries.first().expect("selected dependency");
            assert_eq!(library.name, "example:api:2");
            assert!(library.test && library.binary.is_none() && library.sources.is_none());
        }
        project.read_with(cx, |project, cx| {
            assert!(!before.is_current(project, tree, cx));
            assert!(imports.is_current(project, tree, cx));
        });
        install(cx);
        assert!(!project.read_with(cx, |project, cx| imports.is_current(project, tree, cx)));
        let before_settings =
            project.read_with(cx, |project, cx| Imports::capture(project, tree, cx));
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(&json!({
                    "gradle_installations":{(root.to_str().expect("root")):root.join("another-gradle")}
                }).to_string(), cx).result().expect("Gradle settings");
            });
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert!(!before_settings.is_current(project, tree, cx));
            assert!(project.current_gradle_projects(cx).is_empty());
            let stale = Imports::capture(project, tree, cx);
            assert!(stale.modules().is_empty());
            let boundaries = stale.fallback_boundaries();
            for path in ["left", "right/code", "left/code/vendor", "shared"] {
                assert!(boundaries.contains(&root.join(path)), "{path}");
            }
        });
    }
}
