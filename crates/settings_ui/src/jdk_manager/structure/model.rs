use super::*;
use project::{
    gradle,
    java_project::{JavaImportStatus, JavaModule, JavaOrigin, JavaProjectKind, JavaRootKind},
    maven::{MavenModule, MavenStatus},
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Index {
    pub manifests: BTreeMap<PathBuf, Vec<ProjectPath>>,
    pub has_java: bool,
}

pub(super) fn manifest(name: Option<&str>) -> bool {
    matches!(
        name,
        Some(
            "pom.xml"
                | "build.gradle"
                | "build.gradle.kts"
                | "settings.gradle"
                | "settings.gradle.kts"
                | ".classpath"
        )
    )
}

#[derive(Default)]
pub(super) struct Module<'a> {
    pub jdt: Option<&'a JavaModule>,
    pub maven: Option<&'a MavenModule>,
    pub gradle: Option<&'a gradle::Module>,
    pub files: Vec<ProjectPath>,
}

pub(super) struct Folder {
    pub label: &'static str,
    pub origin: String,
    pub color: Color,
}

pub(super) fn folder(kind: JavaRootKind, test: bool, origin: impl Into<String>) -> Folder {
    let (label, color) = match (kind, test) {
        (JavaRootKind::Source, false) => (ui::t("Source directory"), Color::Accent),
        (JavaRootKind::Source, true) => (ui::t("Test source directory"), Color::Success),
        (JavaRootKind::Resource, false) => (ui::t("Resources"), Color::Modified),
        (JavaRootKind::Resource, true) => (ui::t("Test resources"), Color::Success),
        (JavaRootKind::Unknown, _) => (ui::t("Unknown"), Color::Muted),
    };
    Folder {
        label,
        color,
        origin: origin.into(),
    }
}

impl Module<'_> {
    pub fn name(&self, path: &Path) -> String {
        self.maven
            .map(|module| module.artifact_id.clone())
            .or_else(|| self.gradle.map(|module| module.display_name().to_owned()))
            .or_else(|| self.jdt.and_then(|module| module.name.clone()))
            .unwrap_or_else(|| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
    }

    pub fn system(&self) -> &'static str {
        if self.maven.is_some()
            || self
                .files
                .iter()
                .any(|file| file.path.file_name() == Some("pom.xml"))
        {
            return "Maven";
        }
        if self.gradle.is_some()
            || self.files.iter().any(|file| {
                file.path
                    .file_name()
                    .is_some_and(|name| name.contains(".gradle"))
            })
        {
            return "Gradle";
        }
        match self.jdt.map(|module| module.kind) {
            Some(JavaProjectKind::Maven) => "Maven",
            Some(JavaProjectKind::Gradle) => "Gradle",
            Some(JavaProjectKind::Eclipse) => "Eclipse",
            _ if self
                .files
                .iter()
                .any(|file| file.path.file_name() == Some(".classpath")) =>
            {
                "Eclipse"
            }
            _ => "Java",
        }
    }

    pub fn folders(&self) -> BTreeMap<PathBuf, Folder> {
        let mut result = BTreeMap::new();
        if let Some(module) = self.jdt {
            for root in &module.roots {
                let mut source = match root.kind_origin {
                    JavaOrigin::Jdt => "JDT LS",
                    JavaOrigin::Convention => ui::t("Inferred from path"),
                    JavaOrigin::Build => ui::t("Build model"),
                    JavaOrigin::Unknown => ui::t("Unknown"),
                }
                .to_string();
                if let Some(set) = &root.source_set {
                    source.push_str(&format!(" · {set}"));
                }
                if root.generated.is_some() {
                    source.push_str(&format!(" · {}", ui::t("Generated")));
                }
                result.insert(root.path.clone(), folder(root.kind, root.test, source));
            }
        }
        if let Some(module) = self.maven {
            for (test, source, resources) in [
                (false, &module.source_directory, &module.resources),
                (true, &module.test_source_directory, &module.test_resources),
            ] {
                if let Some(path) = source {
                    result.insert(path.clone(), folder(JavaRootKind::Source, test, "Maven"));
                }
                for path in resources {
                    result.insert(path.clone(), folder(JavaRootKind::Resource, test, "Maven"));
                }
            }
        }
        if let Some(module) = self.gradle {
            for set in &module.source_sets {
                for (kind, paths) in [
                    (JavaRootKind::Source, &set.java),
                    (JavaRootKind::Resource, &set.resources),
                ] {
                    for path in paths {
                        result.insert(
                            path.clone(),
                            folder(kind, set.test, format!("Gradle · {}", set.name)),
                        );
                    }
                }
            }
        }
        result
    }
}

#[derive(Default)]
pub(super) struct Model<'a> {
    pub modules: BTreeMap<PathBuf, Module<'a>>,
    pub issues: Vec<(Option<PathBuf>, String)>,
    pub maven_issues: BTreeMap<PathBuf, &'static str>,
    pub sdk_issues: Vec<(Option<PathBuf>, String, Section, JdkRole)>,
    pub loading: bool,
    pub imported: bool,
    pub launchers: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Reports {
    snapshots: Vec<(
        JavaImportStatus,
        Option<Arc<project::java_project::JavaProjectSnapshot>>,
    )>,
    reactors: Vec<(
        PathBuf,
        Option<Arc<project::maven::MavenModel>>,
        Option<String>,
        MavenStatus,
        bool,
    )>,
    builds: Vec<Arc<gradle::GradleProject>>,
}

impl Reports {
    pub fn read(project: &Project, id: WorktreeId, root: &Path, cx: &App) -> Self {
        let snapshots = project
            .java_projects_for_worktree(id)
            .map(|(_, state)| (state.status().clone(), state.snapshot().cloned()))
            .collect();
        let mut reactors = Vec::new();
        if let Some(store) = project
            .maven_store()
            .map(|store| store.read(cx))
            .filter(|store| store.enabled())
        {
            for reactor in store
                .roots()
                .filter(|reactor| reactor.directory.starts_with(root))
            {
                reactors.push((
                    reactor.directory.clone(),
                    reactor.model.clone(),
                    reactor.importer_java_version.clone(),
                    reactor.status.clone(),
                    reactor.stale,
                ));
            }
        }
        let builds = project
            .current_gradle_projects(cx)
            .into_iter()
            .filter(|build| build.tree == id)
            .collect();
        Self {
            snapshots,
            reactors,
            builds,
        }
    }
}

impl<'a> Model<'a> {
    pub fn build(reports: &'a Reports, root: &Path, index: &Index) -> Self {
        let mut model = Self::default();
        for (directory, files) in &index.manifests {
            if directory.starts_with(&root) {
                model.modules.entry(directory.clone()).or_default().files = files.clone();
            }
        }
        for (status, snapshot) in &reports.snapshots {
            match status {
                JavaImportStatus::Ready => {}
                JavaImportStatus::Loading => model.loading = true,
                JavaImportStatus::AwaitingBuildSync => model
                    .issues
                    .push((None, ui::t("Waiting for build synchronization.").into())),
                JavaImportStatus::Restricted => {
                    model.issues.push((None, ui::t("Restricted Mode").into()))
                }
                JavaImportStatus::Failed(_) => {}
            }
            let Some(snapshot) = snapshot else { continue };
            model.imported |= *status == JavaImportStatus::Ready;
            for module in snapshot
                .modules()
                .filter(|module| module.directory.starts_with(&root))
            {
                let path = &module.directory;
                model.modules.entry(path.clone()).or_default().jdt = Some(module);
                if module.unresolved_entries > 0 {
                    model.issues.push((
                        Some(path.clone()),
                        format!(
                            "{}: {}",
                            ui::t("Unresolved classpath entries"),
                            module.unresolved_entries
                        ),
                    ));
                }
                for dependency in snapshot.unresolved_dependencies(path) {
                    model.issues.push((
                        Some(path.clone()),
                        format!("{}: {dependency}", ui::t("Unresolved module")),
                    ));
                }
            }
            for cycle in snapshot.graph().cycles() {
                let members = cycle
                    .iter()
                    .map(|path| relative(&root, path))
                    .collect::<Vec<_>>()
                    .join(" → ");
                model.issues.push((
                    cycle.first().cloned(),
                    format!("{}: {members}", ui::t("Circular dependency")),
                ));
            }
        }
        for (directory, effective, version, status, stale) in &reports.reactors {
            if matches!(status, MavenStatus::Restricted) {
                continue;
            }
            if matches!(status, MavenStatus::Syncing) {
                model.loading = true;
            }
            if matches!(status, MavenStatus::Failed(_)) {
                model.maven_issues.insert(
                    directory.clone(),
                    ui::t("Maven import failed. Check the Maven settings and try again."),
                );
            } else if *stale {
                model.maven_issues.insert(
                    directory.clone(),
                    ui::t("Maven model needs synchronization."),
                );
            }
            if *stale || matches!(status, MavenStatus::Failed(_)) {
                continue;
            }
            let Some(effective) = effective else { continue };
            model.imported = true;
            if let Some(version) = version {
                model
                    .launchers
                    .insert(format!("Maven · {} · {version}", relative(root, directory)));
            }
            for module in &effective.modules {
                let Some(directory) = module
                    .directory()
                    .or_else(|| (effective.modules.len() == 1).then_some(directory.as_path()))
                else {
                    continue;
                };
                if directory.starts_with(&root)
                    && !directory
                        .components()
                        .any(|part| part == Component::ParentDir)
                {
                    model.modules.entry(directory.to_owned()).or_default().maven = Some(module);
                }
            }
        }
        for build in &reports.builds {
            model.imported = true;
            model.launchers.insert(format!(
                "Gradle {} · JDK {} · {}",
                build.gradle_version,
                build.jvm_version,
                build.jvm_home.display()
            ));
            for module in &build.modules {
                if !module.directory.starts_with(&root) {
                    continue;
                }
                model
                    .modules
                    .entry(module.directory.clone())
                    .or_default()
                    .gradle = Some(module);
                for dependency in module
                    .dependencies
                    .iter()
                    .filter(|dependency| dependency.unresolved)
                {
                    model.issues.push((
                        Some(module.directory.clone()),
                        format!(
                            "{}: {}",
                            ui::t("Unresolved dependency"),
                            dependency.requested
                        ),
                    ));
                }
            }
        }
        if index.has_java && model.modules.is_empty() {
            model.modules.insert(root.to_path_buf(), Module::default());
        }
        model
    }

    pub fn selected(&self, path: Option<&Path>) -> Option<&Path> {
        let path = path?;
        let mut source_owners = self.modules.iter().filter(|(_, module)| {
            module
                .jdt
                .is_some_and(|module| module.roots.iter().any(|root| path.starts_with(&root.path)))
        });
        if let Some((owner, _)) = source_owners.next()
            && source_owners.next().is_none()
        {
            return Some(owner);
        }
        path.ancestors()
            .find_map(|parent| self.modules.get_key_value(parent))
            .map(|(path, _)| path.as_path())
    }
}

pub(super) fn relative(root: &Path, path: &Path) -> String {
    if path == root {
        return ".".into();
    }
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_module_selection_and_root_boundaries() {
        let root = std::env::temp_dir().join("structure");
        let mut index = Index::default();
        for directory in [
            root.clone(),
            root.join("api"),
            root.join("api/child"),
            root.with_file_name("elsewhere"),
        ] {
            index.manifests.insert(directory, Vec::new());
        }
        let reports = Reports::default();
        let model = Model::build(&reports, &root, &index);
        assert_eq!(model.modules.len(), 3);
        assert_eq!(
            model.selected(Some(&root.join("api/child/Foo.java"))),
            Some(root.join("api/child").as_path())
        );
        assert_eq!(
            model.selected(Some(&root.join("api-extra/Bar.java"))),
            Some(root.as_path())
        );
        assert!(scope_for(&root, &root).module.is_none());
        assert_eq!(
            scope_for(&root, &root.join("api")).module,
            Some(root.join("api"))
        );
    }

    #[test]
    fn imported_resources_override_path_conventions() {
        use project::java_project::{JavaCompilerSettings, JavaSourceRoot};
        let directory = std::env::temp_dir().join("structure");
        let assets = directory.join("test-data");
        let jdt = JavaModule {
            directory: directory.clone(),
            name: None,
            kind: JavaProjectKind::Gradle,
            roots: vec![JavaSourceRoot {
                path: assets.clone(),
                kind: JavaRootKind::Source,
                kind_origin: JavaOrigin::Convention,
                test: false,
                source_set: None,
                generated: None,
                output: None,
            }],
            output: None,
            dependencies: vec![],
            libraries: vec![],
            compiler: JavaCompilerSettings::default(),
            unresolved_entries: 0,
        };
        let gradle = gradle::Module {
            build_path: ":".into(),
            path: ":api".into(),
            name: "api".into(),
            directory,
            parent: None,
            build_file: None,
            incomplete: false,
            source_sets: vec![gradle::SourceSet {
                name: "integrationTest".into(),
                test: true,
                java: vec![],
                resources: vec![assets.clone()],
                classes: vec![],
                compiler_home: None,
                compiler_version: None,
                release: None,
            }],
            catalogs: vec![],
            dependencies: vec![],
            tasks: vec![],
        };
        let module = Module {
            jdt: Some(&jdt),
            gradle: Some(&gradle),
            ..Default::default()
        };
        let folders = module.folders();
        assert_eq!(folders.len(), 1);
        let folder = folders.get(&assets).expect("Gradle test resources");
        assert_eq!(folder.label, ui::t("Test resources"));
        assert_eq!(folder.origin, "Gradle · integrationTest");
    }
}
