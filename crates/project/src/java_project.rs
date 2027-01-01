pub(crate) mod binary;
pub(crate) mod entry;
pub(crate) mod generated;
mod graph;
mod jdt;
pub(crate) mod source;
mod store;
mod uri;
pub use uri::parse_java_uri;
mod usages;
pub use usages::{
    JavaHierarchyQuery, JavaSymbol, JavaUsage, JavaUsageKind, JavaUsageScope, JavaUsageSnippet,
    JavaUsages,
};

#[cfg(test)]
mod large_import;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, ensure};
pub use graph::JavaDependencyGraph;
pub use jdt::JavaImportProgress;
pub(crate) use jdt::{default_sdk, source_attachment};
use serde::Deserialize;
pub(crate) use store::JavaProjects;
pub use store::{
    JavaImportStatus, JavaModelReload, JavaProjectState, JavaSemanticState, JavaSemanticVersion,
};

pub(crate) fn identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$'))
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

pub(crate) fn qualified(value: &str) -> bool {
    value.len() <= 512 && value.split('.').all(identifier)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaProjectKind {
    Plain,
    Eclipse,
    Maven,
    Gradle,
    Container,
}

// A sample build should remain accessible when opened directly, without advertising
// Java tools for the repository that embeds it. Only inspect worktree-relative paths.
pub(crate) fn is_project_directory(relative: &Path) -> bool {
    !relative.iter().any(|component| {
        matches!(
            component.to_str(),
            Some(
                "fixtures"
                    | "__fixtures__"
                    | "testdata"
                    | "testData"
                    | "examples"
                    | "samples"
                    | "vendor"
                    | "node_modules"
                    | "target"
                    | ".gradle"
                    | ".m2"
                    | ".git"
            )
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum JavaRootKind {
    Source,
    Resource,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaSourceImpact {
    Affected,
    Independent,
    /// An incomplete graph or ambiguous ownership cannot rule out a dependent.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaOrigin {
    Jdt,
    Build,
    Convention,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaSourceRoot {
    pub path: PathBuf,
    pub kind: JavaRootKind,
    /// The server establishes membership. The purpose of a root can be less certain.
    pub kind_origin: JavaOrigin,
    pub test: bool,
    pub source_set: Option<String>,
    /// Absent when no evidence of generation is available.
    pub generated: Option<JavaOrigin>,
    pub output: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaLibrary {
    pub binary: PathBuf,
    pub sources: Option<PathBuf>,
    pub scope: Option<String>,
    pub test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaModuleReference {
    /// JDT workspace name, which need not match any directory name.
    pub project: String,
    pub scope: Option<String>,
    pub test: bool,
    pub without_test_code: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JavaCompilerSettings {
    pub vm_location: Option<PathBuf>,
    pub source: Option<String>,
    pub compliance: Option<String>,
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaModule {
    pub directory: PathBuf,
    pub name: Option<String>,
    pub kind: JavaProjectKind,
    pub roots: Vec<JavaSourceRoot>,
    pub output: Option<PathBuf>,
    pub dependencies: Vec<JavaModuleReference>,
    pub libraries: Vec<JavaLibrary>,
    pub compiler: JavaCompilerSettings,
    pub unresolved_entries: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaPathKind {
    Root(JavaRootKind),
    Classes,
    Library,
    LibrarySources,
    Content,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaPathOwner {
    pub module: PathBuf,
    pub kind: JavaPathKind,
}

#[derive(Debug, Clone)]
pub struct JavaProjectSnapshot {
    pub revision: u64,
    pub root: Arc<Path>,
    /// Explicitly configured default runtime, independent of the server launcher.
    pub default_sdk: Option<PathBuf>,
    pub(crate) processing: BTreeMap<PathBuf, Vec<crate::java_annotation_processing::ProcessingSet>>,
    modules: BTreeMap<PathBuf, Arc<JavaModule>>,
    paths: Arc<BTreeMap<PathBuf, Vec<JavaPathOwner>>>,
    attachments: BTreeMap<PathBuf, Vec<JavaPathOwner>>,
    parents: BTreeMap<PathBuf, (PathBuf, JavaOrigin)>,
    unresolved: BTreeMap<PathBuf, Vec<String>>,
    graph: Arc<JavaDependencyGraph>,
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

pub(crate) fn set_trigger_file(options: &mut Option<serde_json::Value>, path: &Path) {
    if path.extension().is_some_and(|ext| ext == "java")
        && let Ok(uri) = url::Url::from_file_path(path)
        && let Some(object) = options
            .get_or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
    {
        // JDT infers the source root from the package of the opening file in unmanaged folders.
        object
            .entry("triggerFiles")
            .or_insert_with(|| serde_json::json!([uri.as_str()]));
    }
}

impl JavaProjectSnapshot {
    pub(crate) fn index(
        revision: u64,
        root: Arc<Path>,
        default_sdk: Option<PathBuf>,
        modules: BTreeMap<PathBuf, Arc<JavaModule>>,
    ) -> Self {
        let mut names = BTreeMap::new();
        for module in modules.values() {
            if let Some(name) = module.name.as_deref() {
                names
                    .entry(name)
                    .and_modify(|value| *value = None)
                    .or_insert(Some(&module.directory));
            }
        }
        let mut paths = BTreeMap::<PathBuf, Vec<JavaPathOwner>>::new();
        let mut attachments = BTreeMap::<PathBuf, Vec<JavaPathOwner>>::new();
        let mut parents = BTreeMap::new();
        let mut edges = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
        let mut unresolved = BTreeMap::<PathBuf, Vec<String>>::new();
        for (directory, module) in &modules {
            if let Some(parent) = directory
                .ancestors()
                .skip(1)
                .find(|path| modules.contains_key(*path))
            {
                parents.insert(
                    directory.clone(),
                    (parent.to_owned(), JavaOrigin::Convention),
                );
            }
            let mut add = |path: &Path, kind| {
                let owners = paths.entry(path.to_owned()).or_default();
                let owner = JavaPathOwner {
                    module: directory.clone(),
                    kind,
                };
                if owners.last() != Some(&owner) {
                    owners.push(owner);
                }
            };
            add(directory, JavaPathKind::Content);
            if let Some(output) = &module.output {
                add(output, JavaPathKind::Classes);
            }
            for source in &module.roots {
                add(&source.path, JavaPathKind::Root(source.kind));
                if let Some(output) = &source.output {
                    add(output, JavaPathKind::Classes);
                }
            }
            for library in &module.libraries {
                add(&library.binary, JavaPathKind::Library);
                if let Some(sources) = &library.sources {
                    attachments
                        .entry(sources.clone())
                        .or_default()
                        .push(JavaPathOwner {
                            module: directory.clone(),
                            kind: JavaPathKind::LibrarySources,
                        });
                }
            }
            if module.kind == JavaProjectKind::Container {
                continue;
            }
            let dependencies = edges.entry(directory.clone()).or_default();
            for reference in &module.dependencies {
                if let Some(Some(target)) = names.get(reference.project.as_str()) {
                    dependencies.insert((*target).clone());
                } else {
                    unresolved
                        .entry(directory.clone())
                        .or_default()
                        .push(reference.project.clone());
                }
            }
        }
        Self {
            revision,
            root,
            default_sdk,
            processing: BTreeMap::new(),
            modules,
            paths: Arc::new(paths),
            attachments,
            parents,
            unresolved,
            graph: Arc::new(JavaDependencyGraph::new(edges)),
        }
    }

    pub fn modules(&self) -> impl ExactSizeIterator<Item = &JavaModule> {
        self.modules.values().map(Arc::as_ref)
    }

    pub fn module(&self, directory: &Path) -> Option<&JavaModule> {
        self.modules.get(directory).map(Arc::as_ref)
    }

    /// A containment fallback is not evidence of Maven parent inheritance.
    pub fn parent(&self, directory: &Path) -> Option<(&Path, JavaOrigin)> {
        self.parents
            .get(directory)
            .map(|(path, origin)| (path.as_path(), *origin))
    }

    /// A partial graph cannot justify excluding another source in the tree.
    pub fn affected_java_sources<'a>(
        &self,
        changed: &BTreeSet<PathBuf>,
        open: impl Iterator<Item = &'a PathBuf>,
    ) -> BTreeSet<PathBuf> {
        let impact = self.java_source_impact(changed);
        open.filter(|path| impact(path) != JavaSourceImpact::Independent)
            .cloned()
            .collect()
    }

    /// Compute the reverse closure once so discovery can stream the worktree
    /// without materializing all its absolute paths before applying a file limit.
    pub fn java_source_impact<'a>(
        &'a self,
        changed: &'a BTreeSet<PathBuf>,
    ) -> impl Fn(&Path) -> JavaSourceImpact + 'a {
        let mut production = BTreeSet::new();
        let mut tests = BTreeSet::new();
        let mut unknown = !self.unresolved.is_empty();
        for source in changed {
            match self.source_ownership(source) {
                Some((module, Some(root))) if root.generated.is_none() => {
                    if root.test {
                        tests.insert(module.directory.clone());
                    } else {
                        production.insert(module.directory.clone());
                    }
                }
                _ => unknown = true,
            }
        }
        let consumers = self.graph.affected(&production);
        let test_consumers = self.graph.affected(&tests);
        move |path| {
            if !path.starts_with(self.root.as_ref()) || changed.contains(path) {
                return JavaSourceImpact::Independent;
            }
            match self.source_ownership(path) {
                Some((_, Some(root))) if root.generated.is_some() => JavaSourceImpact::Independent,
                Some((module, Some(root))) if !unknown => {
                    if consumers.contains(&module.directory)
                        || (root.test && test_consumers.contains(&module.directory))
                    {
                        JavaSourceImpact::Affected
                    } else {
                        JavaSourceImpact::Independent
                    }
                }
                _ => JavaSourceImpact::Unknown,
            }
        }
    }

    pub fn graph(&self) -> &JavaDependencyGraph {
        &self.graph
    }

    pub fn unresolved_dependencies(&self, directory: &Path) -> &[String] {
        self.unresolved.get(directory).map_or(&[], Vec::as_slice)
    }

    /// Accepts an absolute file, archive, or a path below an archive. Never opens it.
    pub fn owners(&self, path: &Path) -> &[JavaPathOwner] {
        if !absolute(path) {
            return &[];
        }
        path.ancestors()
            .find_map(|ancestor| {
                self.attachments
                    .get(ancestor)
                    .or_else(|| self.paths.get(ancestor))
            })
            .map_or(&[], Vec::as_slice)
    }

    /// Duplicate declarations of a source root can disagree on the source set.
    /// Retain a known module without inferring a test scope from its directory name.
    pub fn source_ownership(&self, path: &Path) -> Option<(&JavaModule, Option<&JavaSourceRoot>)> {
        let owners = self.owners(path);
        let owner = owners.first()?;
        if owners.iter().any(|other| other.module != owner.module) {
            return None;
        }
        let module = self.module(&owner.module)?;
        if owners.iter().any(|other| {
            !matches!(
                other.kind,
                JavaPathKind::Root(JavaRootKind::Source) | JavaPathKind::Content
            )
        }) {
            return Some((module, None));
        }
        let matching = module
            .roots
            .iter()
            .filter(|root| path.starts_with(&root.path));
        let root = matching
            .clone()
            .max_by_key(|root| root.path.components().count());
        let root = root.filter(|root| {
            root.kind == JavaRootKind::Source
                && root.kind_origin != JavaOrigin::Unknown
                && matching
                    .filter(|other| other.path == root.path)
                    .all(|other| {
                        other.kind == root.kind
                            && other.kind_origin != JavaOrigin::Unknown
                            && other.test == root.test
                            && other.source_set == root.source_set
                            && other.generated == root.generated
                    })
        });
        Some((module, root))
    }

    /// Check a single invocation in caller-to-callee order, even for backward traces.
    pub(crate) fn permits_value_flow(&self, caller: &Path, callee: &Path) -> bool {
        let source = |path: &Path| {
            let (module, root) = self.source_ownership(path)?;
            let root = root?;
            if path.extension()? != "java"
                || path == root.path
                || module.kind == JavaProjectKind::Container
                || !module.directory.starts_with(&self.root)
                || !root.path.starts_with(&module.directory)
                || root.generated.is_some()
                || !matches!(
                    (root.source_set.as_deref(), root.test),
                    (None, _) | (Some("main"), false) | (Some("test"), true)
                )
            {
                return None;
            }
            Some((module, root.test))
        };
        let (Some((caller, caller_test)), Some((callee, callee_test))) =
            (source(caller), source(callee))
        else {
            return false;
        };
        if callee_test && !caller_test {
            return false;
        }
        if caller.directory == callee.directory {
            return true;
        }

        // The graph resolves unique JDT names but collapses duplicate classpath entries
        // and drops their scopes. Require the original reference as well.
        if !self
            .graph()
            .dependencies(&caller.directory)
            .is_some_and(|dependencies| dependencies.contains(&callee.directory))
        {
            return false;
        }
        let mut references = caller
            .dependencies
            .iter()
            .filter(|reference| Some(&reference.project) == callee.name.as_ref());
        let (Some(reference), None) = (references.next(), references.next()) else {
            return false;
        };
        if (reference.test && !caller_test) || (reference.without_test_code && callee_test) {
            return false;
        }
        // Eclipse CPE_PROJECT entries can carry no Maven or Gradle scope at all.
        match reference.scope.as_deref() {
            None | Some("compile" | "provided" | "main") => true,
            Some("test" | "testCompile") => caller_test,
            _ => false,
        }
    }

    fn cache_attachment(
        snapshot: &mut Arc<Self>,
        module: &Path,
        resolved: &JavaLibrary,
    ) -> Result<bool> {
        let current = snapshot
            .modules
            .get(module)
            .and_then(|module| {
                module
                    .libraries
                    .iter()
                    .find(|entry| entry.binary == resolved.binary)
            })
            .ok_or_else(|| anyhow::anyhow!("Archive is no longer on the classpath"))?;
        if current.sources == resolved.sources {
            return Ok(false);
        }
        let old = current.sources.clone();
        let snapshot = Arc::make_mut(snapshot);
        let target = snapshot
            .modules
            .get_mut(module)
            .ok_or_else(|| anyhow::anyhow!("Unknown Java module"))?;
        let target = Arc::make_mut(target);
        for entry in &mut target.libraries {
            if entry.binary == resolved.binary {
                entry.sources.clone_from(&resolved.sources);
            }
        }
        if let Some(old) = old
            && !target
                .libraries
                .iter()
                .any(|entry| entry.sources.as_ref() == Some(&old))
            && let Some(owners) = snapshot.attachments.get_mut(&old)
        {
            owners.retain(|owner| owner.module != module);
            if owners.is_empty() {
                snapshot.attachments.remove(&old);
            }
        }
        if let Some(path) = &resolved.sources {
            let owners = snapshot.attachments.entry(path.clone()).or_default();
            if !owners.iter().any(|owner| owner.module == module) {
                owners.push(JavaPathOwner {
                    module: module.to_owned(),
                    kind: JavaPathKind::LibrarySources,
                });
            }
        }
        Ok(true)
    }

    pub fn package_for_directory(&self, directory: &Path) -> Option<String> {
        if !absolute(directory) {
            return None;
        }
        let (path, owners) = directory
            .ancestors()
            .find_map(|path| self.paths.get(path).map(|owners| (path, owners)))?;
        if !owners
            .iter()
            .any(|owner| owner.kind == JavaPathKind::Root(JavaRootKind::Source))
        {
            return None;
        }
        let mut parts = Vec::new();
        for component in directory.strip_prefix(path).ok()?.iter() {
            let part = component.to_str()?;
            if !package_part(part) {
                return None;
            }
            parts.push(part);
        }
        Some(parts.join("."))
    }

    /// Maps an expected package to possible directories without walking the filesystem.
    pub fn package_directories(&self, module: &Path, package: &str) -> Vec<PathBuf> {
        let Some(module) = self.module(module) else {
            return Vec::new();
        };
        if !package.is_empty() && !package.split('.').all(package_part) {
            return Vec::new();
        }
        module
            .roots
            .iter()
            .filter(|root| root.kind == JavaRootKind::Source)
            .map(|root| root.path.join(package.replace('.', "/")))
            .filter(|path| self.package_for_directory(path).as_deref() == Some(package))
            .collect()
    }
}

pub(crate) fn package_part(part: &str) -> bool {
    let mut chars = part.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || matches!(first, '_' | '$'))
        && chars.all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

#[derive(Deserialize)]
struct GradleProject {
    directory: PathBuf,
    parent: Option<PathBuf>,
    roots: Vec<GradleRoot>,
    #[serde(default, rename = "annotationProcessing")]
    processing: Vec<crate::java_annotation_processing::ProcessingSet>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GradleRoot {
    path: PathBuf,
    kind: JavaRootKind,
    source_set: String,
    test: bool,
}

impl JavaProjectSnapshot {
    /// Consumes the output of script/java-source-sets.gradle for this import only.
    /// Gradle declares directories even when they don't exist on JDT's active classpath.
    pub fn with_gradle_source_sets(&self, json: &[u8]) -> Result<Self> {
        ensure!(json.len() <= 16 * 1024 * 1024, "Oversized Gradle model");
        let projects: Vec<GradleProject> = serde_json::from_slice(json)?;
        let mut modules = self.modules.clone();
        let mut processing = BTreeMap::new();
        let mut parents = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut matched = false;
        for project in projects {
            ensure!(
                absolute(&project.directory) && project.directory.starts_with(&self.root),
                "Gradle project outside this worktree"
            );
            ensure!(
                seen.insert(project.directory.clone()),
                "Duplicate Gradle project"
            );
            let Some(module) = modules.get_mut(&project.directory) else {
                continue;
            };
            if !project.processing.is_empty() {
                ensure!(
                    module.kind == JavaProjectKind::Gradle,
                    "Processor paths require a Gradle module"
                );
                for set in &project.processing {
                    set.validate_gradle(
                        module,
                        &project
                            .roots
                            .iter()
                            .map(|root| (root.source_set.as_str(), root.test))
                            .collect(),
                    )?;
                }
                processing.insert(project.directory.clone(), project.processing);
            }
            if !matches!(
                module.kind,
                JavaProjectKind::Gradle | JavaProjectKind::Container
            ) {
                continue;
            }
            if let Some(parent) = project.parent {
                ensure!(
                    parent != project.directory && self.modules.contains_key(&parent),
                    "Unknown Gradle parent"
                );
                parents.insert(project.directory.clone(), parent);
            }
            let mut roles = BTreeMap::new();
            for role in project.roots {
                ensure!(
                    absolute(&role.path) && role.path.starts_with(&self.root),
                    "Gradle source root outside this worktree"
                );
                if roles.insert(role.path.clone(), role).is_some() {
                    anyhow::bail!("Ambiguous Gradle source set");
                }
            }
            for root in &mut Arc::make_mut(module).roots {
                let Some(role) = roles.get(&root.path) else {
                    continue;
                };
                ensure!(
                    role.kind != JavaRootKind::Unknown && !role.source_set.is_empty(),
                    "Incomplete Gradle source set"
                );
                if root.kind_origin != JavaOrigin::Jdt {
                    root.kind = role.kind;
                    root.kind_origin = JavaOrigin::Build;
                }
                root.test = role.test;
                root.source_set = Some(role.source_set.clone());
                matched = true;
            }
        }
        ensure!(matched, "Gradle source sets do not match this JDT import");
        let mut snapshot = Self::index(
            self.revision,
            self.root.clone(),
            self.default_sdk.clone(),
            modules,
        );
        for (module, parent) in parents {
            snapshot.parents.insert(module, (parent, JavaOrigin::Build));
        }
        let mut visited = BTreeSet::new();
        for module in snapshot.parents.keys() {
            let mut ancestors = BTreeSet::new();
            let mut current = module;
            while let Some((parent, _)) = snapshot.parents.get(current) {
                if visited.contains(current) {
                    break;
                }
                ensure!(ancestors.insert(current), "Cyclic Gradle project hierarchy");
                current = parent;
            }
            visited.extend(ancestors);
        }
        snapshot.add_processor_paths(processing)?;
        Ok(snapshot)
    }
}

impl JavaProjectSnapshot {
    pub(crate) fn valid_generated_root(&self, module: &JavaModule, root: &JavaSourceRoot) -> bool {
        let path = &root.path;
        if root.kind != JavaRootKind::Source
            || !matches!(root.generated, Some(JavaOrigin::Jdt | JavaOrigin::Build))
            || !absolute(path)
            || path == &module.directory
            || !path.starts_with(&module.directory)
            || !matches!(self.owners(path),[owner] if owner.module==module.directory && owner.kind==JavaPathKind::Root(JavaRootKind::Source))
        {
            return false;
        }
        // A prefix lock must not cover a nested hand-written source tree or
        // a second module, even when the outer entry has m2e-apt=true.
        !self
            .paths
            .range(path.clone()..)
            .take_while(|(other, _)| other.starts_with(path))
            .any(|(other, _)| other != path)
            && !module.roots.iter().any(|other| {
                other.path == *path && (other.test != root.test || other.generated.is_none())
            })
    }

    pub(crate) fn generated_roots(&self) -> BTreeSet<PathBuf> {
        self.modules()
            .flat_map(|module| {
                module
                    .roots
                    .iter()
                    .filter(move |root| self.valid_generated_root(module, root))
            })
            .map(|root| root.path.clone())
            .collect()
    }

    pub(crate) fn add_processor_paths(
        &mut self,
        inputs: BTreeMap<PathBuf, Vec<crate::java_annotation_processing::ProcessingSet>>,
    ) -> Result<()> {
        for (directory, mut sets) in inputs {
            let Some(module) = self.modules.get(&directory) else {
                continue;
            };
            let mut generated = BTreeMap::<PathBuf, (bool, String)>::new();
            let mut conflicts = BTreeSet::new();
            for set in &sets {
                let Some(root) = &set.generated else { continue };
                if set.proc_mode.as_deref() == Some("none") {
                    continue;
                }
                let role = (set.test, set.source_set.clone());
                if generated
                    .insert(root.clone(), role.clone())
                    .is_some_and(|old| old != role)
                {
                    conflicts.insert(root.clone());
                }
            }
            for (path, (test, _)) in generated {
                let valid = absolute(&path)
                    && path != directory
                    && path.starts_with(&directory)
                    && matches!(self.owners(&path),[owner] if owner.module==directory && matches!(owner.kind,JavaPathKind::Root(JavaRootKind::Source)|JavaPathKind::Content))
                    && !self
                        .paths
                        .range(path.clone()..)
                        .take_while(|(other, _)| other.starts_with(&path))
                        .any(|(other, _)| other != &path)
                    && !module.roots.iter().any(|existing| {
                        path.starts_with(&existing.path)
                            && (existing.path != path
                                || existing.test != test
                                || existing.generated.is_none())
                    })
                    && !conflicts.contains(&path);
                if !valid {
                    for set in sets
                        .iter_mut()
                        .filter(|s| s.generated.as_ref() == Some(&path))
                    {
                        set.incomplete = true;
                        set.generated = None;
                    }
                }
            }
            let module = Arc::make_mut(
                self.modules
                    .get_mut(&directory)
                    .ok_or_else(|| anyhow::anyhow!("Missing Java module"))?,
            );
            for set in &sets {
                let Some(path) = &set.generated else { continue };
                if set.proc_mode.as_deref() == Some("none") {
                    continue;
                }
                if let Some(existing) = module.roots.iter_mut().find(|root| root.path == *path) {
                    if existing.generated != Some(JavaOrigin::Jdt) {
                        existing.generated = Some(JavaOrigin::Build);
                    }
                    existing
                        .source_set
                        .get_or_insert_with(|| set.source_set.clone());
                    continue;
                }
                module.roots.push(JavaSourceRoot {
                    path: path.clone(),
                    kind: JavaRootKind::Source,
                    kind_origin: JavaOrigin::Build,
                    generated: Some(JavaOrigin::Build),
                    test: set.test,
                    source_set: Some(set.source_set.clone()),
                    output: None,
                });
                Arc::make_mut(&mut self.paths).insert(
                    path.clone(),
                    vec![JavaPathOwner {
                        module: directory.clone(),
                        kind: JavaPathKind::Root(JavaRootKind::Source),
                    }],
                );
            }
            self.processing.insert(directory, sets);
        }
        Ok(())
    }
}
