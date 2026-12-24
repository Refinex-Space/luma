use super::{Batch, Fact, Operation, Query, Scope};
use crate::{
    Project,
    java_project::{JavaModule, JavaProjectKind, JavaProjectSnapshot},
    maven::{
        MavenDependency, MavenModel, MavenModule,
        graph::{self, MavenResolution},
    },
};
use gpui::{AppContext as _, Context, Task};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
    sync::Arc,
};

pub(super) fn collect(
    project: &mut Project,
    scope: Scope,
    query: Query,
    cx: &mut Context<Project>,
) -> Task<anyhow::Result<Batch>> {
    let configured = (query.operation == Operation::Sdk).then(|| {
        (
            crate::java_runtime::jdk_settings(cx),
            crate::java_runtime::local_roots(&project.worktree_store(), cx),
        )
    });
    cx.background_spawn(async move {
        if !scope.allows(&scope.root) {
            return Ok(Batch::unavailable("java_project_unavailable"));
        }
        let build = Build::new(scope.model.as_deref(), &scope.maven, |path| {
            scope.allows(path)
        });
        let mut batch = build.query(&scope.root, &query);
        if let Some((settings, roots)) = configured {
            project_sdk(&scope, &settings, &roots, &mut batch);
        }
        Ok(batch)
    })
}

#[derive(Clone, Copy)]
struct Import<'a> {
    reactor: &'a MavenModel,
    index: usize,
    module: &'a MavenModule,
}

#[derive(Default)]
struct Module<'a> {
    java: Option<&'a JavaModule>,
    maven: Option<Import<'a>>,
}

impl Module<'_> {
    fn name(&self) -> Option<&str> {
        self.java
            .and_then(|module| module.name.as_deref())
            .filter(|name| identifier(name))
            .or_else(|| self.maven.map(|import| import.module.artifact_id.as_str()))
    }

    fn matches(&self, name: &str) -> bool {
        self.name() == Some(name)
            || self
                .maven
                .is_some_and(|import| matches_coordinate(&import.module.coordinate(), name))
    }

    fn fact(&self, mut row: Fact) -> Fact {
        row.module = self.name().map(str::to_owned);
        row
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || "._-".contains(character))
}

fn matches_coordinate(coordinate: &str, name: &str) -> bool {
    if coordinate == name {
        return true;
    }
    if name.matches(':').count() == 1 {
        return coordinate
            .strip_prefix(name)
            .is_some_and(|suffix| suffix.starts_with(':'));
    }
    // A compact GAV is an unclassified jar. A tests jar or another type is a distinct artifact.
    coordinate
        .rsplit_once(':')
        .zip(name.rsplit_once(':'))
        .is_some_and(|((_, version), (_, requested))| {
            version == requested
                && graph::key(name).is_some_and(|key| graph::key(coordinate) == Some(key))
        })
}

fn artifact(coordinate: &str) -> Option<(String, String)> {
    if coordinate.len() > 512 {
        return None;
    }
    let key = graph::key(coordinate)?;
    let mut parts = coordinate.split(':');
    let (group, artifact, version) = (parts.next()?, parts.next()?, parts.next_back()?);
    Some((key, format!("{group}:{artifact}:{version}")))
}

struct Build<'a> {
    java: Option<&'a JavaProjectSnapshot>,
    modules: BTreeMap<&'a Path, Module<'a>>,
    // A denied reactor module must not reappear as an external artifact.
    locations: BTreeMap<String, Option<&'a Path>>,
    reasons: BTreeSet<&'static str>,
}

impl<'a> Build<'a> {
    fn new(
        java: Option<&'a JavaProjectSnapshot>,
        maven: &'a [Arc<MavenModel>],
        allows: impl Fn(&Path) -> bool,
    ) -> Self {
        let mut modules = BTreeMap::<&Path, Module>::new();
        let mut locations = BTreeMap::new();
        let mut reasons = BTreeSet::new();
        if let Some(snapshot) = java {
            for module in snapshot.modules() {
                if allows(&module.directory)
                    && (module.kind != JavaProjectKind::Maven
                        || allows(&module.directory.join("pom.xml")))
                {
                    modules.entry(&module.directory).or_default().java = Some(module);
                } else {
                    reasons.insert("java_module_unavailable");
                }
            }
        }
        let mut imports = BTreeMap::new();
        for reactor in maven {
            for (index, module) in reactor.modules.iter().enumerate() {
                let coordinate = module.coordinate();
                let directory = module.directory().filter(|path| {
                    allows(path)
                        && allows(&path.join("pom.xml"))
                        && artifact(&coordinate).is_some()
                        && identifier(&module.packaging)
                });
                locations
                    .entry(coordinate)
                    .and_modify(|entry| *entry = None)
                    .or_insert(directory);
                if let Some(directory) = directory {
                    imports
                        .entry(directory)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(Import {
                            reactor,
                            index,
                            module,
                        }));
                } else {
                    reasons.insert("maven_location_unavailable");
                }
            }
        }
        for (directory, import) in imports {
            if let Some(import) = import
                && locations.get(&import.module.coordinate()) == Some(&Some(directory))
            {
                modules.entry(directory).or_default().maven = Some(import);
            } else {
                reasons.insert("ambiguous_maven_module");
            }
        }
        Self {
            java,
            modules,
            locations,
            reasons,
        }
    }

    fn query(&self, root: &Path, query: &Query) -> Batch {
        let mut batch = Batch {
            reasons: self.reasons.clone(),
            ..Batch::default()
        };
        let name = query.name.as_deref();
        if self.locations.is_empty()
            && matches!(
                query.operation,
                Operation::MavenModel | Operation::DependencyTree | Operation::DependencyImpact
            )
        {
            return Batch::unavailable("maven_model_unavailable");
        }
        if self.java.is_none() && self.locations.is_empty() {
            return Batch::unavailable("java_project_unavailable");
        }
        match query.operation {
            Operation::ModuleImpact | Operation::ModuleDependencies => {
                self.edges(query, &mut batch)
            }
            Operation::MavenModel | Operation::DependencyTree | Operation::DependencyImpact => {
                if query.operation == Operation::DependencyImpact && name.is_none() {
                    return Batch::unavailable("dependency_coordinate_required");
                }
                if query.operation != Operation::MavenModel
                    && let Some(name) = name
                    && !name
                        .split_once(':')
                        .is_some_and(|(group, artifact)| identifier(group) && identifier(artifact))
                    && graph::key(name).is_none()
                {
                    return Batch::unavailable("dependency_coordinate_required");
                }
                for (directory, module) in &self.modules {
                    let Some(import) = module.maven else { continue };
                    if query.module.is_some() && module.name() != query.module.as_deref() {
                        continue;
                    }
                    let pom = directory.join("pom.xml");
                    let more = if query.operation == Operation::MavenModel {
                        self.effective(module, import.module, &pom, name, &mut batch)
                    } else {
                        self.selected(module, import, &pom, query, &mut batch)
                    };
                    if !more {
                        break;
                    }
                }
            }
            Operation::Sdk | Operation::Project | Operation::Modules => {
                if self.java.is_none() {
                    batch.reasons.insert("java_project_unavailable");
                }
                if query.operation == Operation::Project && query.module.is_none() && name.is_none()
                {
                    batch.push(
                        Fact::new("java_project", "project", root, "project_model", "resolved")
                            .with("modules", self.modules.len().to_string()),
                    );
                }
                for (directory, module) in &self.modules {
                    if name.is_some_and(|name| !module.matches(name))
                        || query.module.is_some() && module.name() != query.module.as_deref()
                    {
                        continue;
                    }
                    let label = module.name().unwrap_or("module");
                    let mut row = if query.operation == Operation::Sdk {
                        let Some(java) = module
                            .java
                            .filter(|java| java.kind != JavaProjectKind::Container)
                        else {
                            continue;
                        };
                        sdk(
                            java,
                            self.java
                                .and_then(|snapshot| snapshot.default_sdk.as_deref()),
                        )
                    } else if let Some(java) = module.java {
                        let kind = match java.kind {
                            JavaProjectKind::Plain => "plain",
                            JavaProjectKind::Eclipse => "eclipse",
                            JavaProjectKind::Maven => "maven",
                            JavaProjectKind::Gradle => "gradle",
                            JavaProjectKind::Container => "container",
                        };
                        Fact::new("java_module", label, *directory, "jdtls", "resolved")
                            .with("kind", kind)
                    } else {
                        Fact::new(
                            "java_module",
                            label,
                            directory.join("pom.xml"),
                            "maven_effective_pom",
                            "resolved",
                        )
                        .with("kind", "maven")
                    };
                    if let Some(import) = module.maven {
                        row = row.with("coordinate", import.module.coordinate());
                    }
                    if !batch.push(module.fact(row)) {
                        break;
                    }
                }
            }
            _ => return Batch::unavailable("unsupported_operation"),
        }
        batch
    }
}

fn project_sdk(
    scope: &Scope,
    settings: &settings::JdkSettingsContent,
    roots: &[std::path::PathBuf],
    batch: &mut Batch,
) {
    use crate::java_runtime::{JdkRole, inspect_jdk, resolve_jdk};
    // Only inspect user-selected installations. A path received from a
    // language server is not authorization to read a local SDK.
    let project = resolve_jdk(settings, &scope.root, None, JdkRole::Project, None);
    let mut known = BTreeMap::new();
    let mut version = |home: Option<&Path>| {
        let path = home?;
        *known
            .entry(path.to_owned())
            .or_insert_with(|| inspect_jdk(path, roots).ok().map(|jdk| jdk.major))
    };
    let project_major = version(project.home.as_deref());
    for row in &mut batch.rows {
        let selection = resolve_jdk(
            settings,
            &scope.root,
            Some(&row.path),
            JdkRole::Module,
            None,
        );
        let home = selection.home.as_deref();
        if let Some(major) = project_major {
            row.detail.insert("project_sdk_major", major.to_string());
        }
        if let Some(major) = version(home) {
            row.detail.insert("configured_sdk_major", major.to_string());
            row.detail
                .insert("inherited", selection.inherited.to_string());
            if scope
                .model
                .as_ref()
                .and_then(|m| m.module(&row.path))
                .and_then(|m| m.compiler.vm_location.as_deref())
                == home
            {
                row.detail.insert("runtime_major", major.to_string());
                continue;
            }
        }
        batch.reasons.insert("sdk_version_unavailable");
    }
}

fn sdk(module: &JavaModule, default_sdk: Option<&Path>) -> Fact {
    let compiler = &module.compiler;
    let relation = match (compiler.vm_location.as_deref(), default_sdk) {
        (Some(module), Some(default)) if module == default => "matches_default",
        (Some(_), Some(_)) => "different",
        (Some(_), None) => "no_default",
        (None, _) => "unknown",
    };
    let mut row = Fact::new("module_sdk", "sdk", &module.directory, "jdtls", "resolved")
        .with("runtime", relation);
    // Compiler levels are independent of the VM version. Never guess a version from its path.
    for (key, level) in [
        ("source", &compiler.source),
        ("compliance", &compiler.compliance),
        ("target", &compiler.target),
    ] {
        if let Some(level) = level
            && let Ok(major) = level.strip_prefix("1.").unwrap_or(level).parse::<u8>()
            && major > 0
        {
            row = row.with(key, major.to_string());
        }
    }
    row
}

impl Build<'_> {
    fn visible(&self, coordinate: &str) -> bool {
        let Some((_, gav)) = artifact(coordinate) else {
            return false;
        };
        match self.locations.get(&gav) {
            None => true,
            Some(None) => false,
            Some(Some(path)) => self
                .modules
                .get(path)
                .and_then(|module| module.maven)
                .is_some_and(|import| import.module.coordinate() == gav),
        }
    }

    fn declaration(&self, row: &mut Fact, dependency: &MavenDependency, batch: &mut Batch) {
        for (key, coordinate, line) in [
            (
                "declared_in",
                dependency.declaration.as_deref(),
                dependency.declaration_line,
            ),
            (
                "version_source",
                dependency.origin.as_deref(),
                dependency.origin_line,
            ),
        ] {
            let Some(coordinate) = coordinate.filter(|name| self.visible(name)) else {
                continue;
            };
            row.detail.insert(key, coordinate.to_owned());
            let Some(Some(directory)) = self.locations.get(coordinate) else {
                continue;
            };
            let Some(line) = line.and_then(|line| line.checked_sub(1)) else {
                continue;
            };
            // help:effective-pom -Dverbose carries a one-based line, but no column.
            let point = lsp::Position::new(line, 0);
            let range = lsp::Range::new(point, point);
            let path = directory.join("pom.xml");
            if key == "declared_in" && path == row.path {
                row.range = Some(range);
            } else if row.related.is_none() && (path != row.path || row.range != Some(range)) {
                row.related = Some((path, range));
                row.detail.insert("related_kind", key.to_owned());
            }
        }
        if row.range.is_none()
            && row
                .detail
                .get("related_kind")
                .is_none_or(|kind| kind != "declared_in")
        {
            batch
                .reasons
                .insert("maven_declaration_location_unavailable");
        }
    }

    fn effective(
        &self,
        module: &Module,
        maven: &MavenModule,
        pom: &Path,
        name: Option<&str>,
        batch: &mut Batch,
    ) -> bool {
        let include_all = name.is_none_or(|name| module.matches(name));
        if include_all {
            let mut row = Fact::new(
                "maven_module",
                maven.coordinate(),
                pom,
                "maven_effective_pom",
                "resolved",
            )
            .with("packaging", &maven.packaging);
            if let Some(parent) = maven
                .parent
                .as_deref()
                .filter(|parent| self.visible(parent))
            {
                row = row.with("parent", parent);
            }
            if !batch.push(module.fact(row)) {
                return false;
            }
        }
        for (kind, dependencies) in [
            ("declared_dependency", &maven.dependencies),
            ("managed_dependency", &maven.managed),
        ] {
            for dependency in dependencies {
                if (!include_all
                    && name.is_some_and(|name| !matches_coordinate(&dependency.coordinate, name)))
                    || !self.visible(&dependency.coordinate)
                    || dependency
                        .declaration
                        .as_deref()
                        .is_some_and(|name| !self.visible(name))
                {
                    continue;
                }
                let mut row = Fact::new(
                    kind,
                    &dependency.coordinate,
                    pom,
                    "maven_effective_pom",
                    "declared",
                )
                .with("scope", dependency_scope(&dependency.scope))
                .with("optional", dependency.optional.to_string())
                .with("exclusions", dependency.exclusions.len().to_string());
                self.declaration(&mut row, dependency, batch);
                if !batch.push(module.fact(row)) {
                    return false;
                }
            }
        }
        true
    }

    fn selected(
        &self,
        module: &Module,
        import: Import,
        pom: &Path,
        query: &Query,
        batch: &mut Batch,
    ) -> bool {
        let declarations = import.declarations(batch);
        let root = import.module.coordinate();
        let mut chain = vec![root.as_str()];
        let mut pending = import
            .module
            .tree
            .iter()
            .rev()
            .map(|item| (1, item))
            .collect::<Vec<_>>();
        let mut declaration = None;
        // The JSON tree is Maven's selected graph. The verbose report also contains omitted paths.
        while let Some((depth, dependency)) = pending.pop() {
            if !self.visible(&dependency.coordinate) {
                continue;
            }
            if depth == 1 {
                declaration = graph::key(&dependency.coordinate)
                    .and_then(|key| declarations.get(&key).copied().flatten());
                if declaration
                    .and_then(|item| item.declaration.as_deref())
                    .is_some_and(|name| !self.visible(name))
                {
                    continue;
                }
            }
            chain.truncate(depth);
            chain.push(&dependency.coordinate);
            pending.extend(
                dependency
                    .children
                    .iter()
                    .rev()
                    .map(|item| (depth + 1, item)),
            );
            if query
                .name
                .as_deref()
                .is_some_and(|name| !matches_coordinate(&dependency.coordinate, name))
            {
                continue;
            }
            let kind = if query.operation == Operation::DependencyImpact {
                "dependency_impact"
            } else {
                "dependency"
            };
            let mut row = Fact::new(
                kind,
                &dependency.coordinate,
                pom,
                "maven_dependency_tree",
                "resolved",
            )
            .with("scope", dependency_scope(&dependency.scope))
            .with("optional", dependency.optional.to_string())
            .with("depth", depth.to_string());
            let path = chain.join(" -> ");
            if path.len() <= 512 {
                row = row.with("chain", path);
            } else {
                batch.reasons.insert("dependency_chain_too_long");
            }
            if let Some(first) = chain.get(1) {
                row = row.with("introduced_by", *first);
            }
            if let Some(declaration) = declaration {
                self.declaration(&mut row, declaration, batch);
            } else {
                batch.reasons.insert("maven_declaration_unavailable");
            }
            if !batch.push(module.fact(row)) {
                return false;
            }
        }
        true
    }
}

fn dependency_scope(scope: &str) -> &'static str {
    match scope {
        "compile" => "compile",
        "provided" => "provided",
        "runtime" => "runtime",
        "test" => "test",
        "system" => "system",
        "import" => "import",
        _ => "unknown",
    }
}

impl<'a> Import<'a> {
    fn declarations(self, batch: &mut Batch) -> BTreeMap<String, Option<&'a MavenDependency>> {
        let mut declarations = BTreeMap::new();
        if let Some(graph) = &self.reactor.graph
            && graph.is_complete(self.index)
            && let Some(root) = graph.root(self.index).and_then(|id| graph.node(id))
        {
            for node in root.children.iter().filter_map(|id| graph.node(*id)) {
                if node.resolution == MavenResolution::Selected
                    && let Some(key) = graph::key(&node.coordinate)
                {
                    declarations.insert(
                        key,
                        node.declaration
                            .and_then(|index| self.module.dependencies.get(index)),
                    );
                }
            }
        } else {
            batch.reasons.insert("maven_verbose_graph_unavailable");
            // A missing conflict report still permits a unique effective declaration by management key.
            for dependency in &self.module.dependencies {
                if let Some(key) = graph::key(&dependency.coordinate) {
                    declarations
                        .entry(key)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(dependency));
                }
            }
        }
        declarations
    }
}

#[derive(Clone, Copy)]
struct Edge<'a> {
    consumer: &'a Path,
    dependency: &'a Path,
    source: &'static str,
    declaration: Option<&'a MavenDependency>,
}

impl Build<'_> {
    fn edges(&self, query: &Query, batch: &mut Batch) {
        let impact = query.operation == Operation::ModuleImpact;
        let mut reverse = BTreeMap::<&Path, Vec<Edge>>::new();
        for (&directory, module) in &self.modules {
            if !impact && query.module.is_some() && module.name() != query.module.as_deref() {
                continue;
            }
            if let Some(import) = module.maven {
                let declarations = import.declarations(batch);
                for dependency in &import.module.tree {
                    let Some((key, gav)) = artifact(&dependency.coordinate) else {
                        continue;
                    };
                    let Some(&Some(target)) = self.locations.get(&gav) else {
                        continue;
                    };
                    let Some(other) = self.modules.get(target).and_then(|module| module.maven)
                    else {
                        continue;
                    };
                    if !std::ptr::eq(import.reactor, other.reactor)
                        || key
                            != format!(
                                "{}:{}:{}",
                                other.module.group_id,
                                other.module.artifact_id,
                                other.module.packaging
                            )
                    {
                        continue;
                    }
                    let declaration = declarations.get(&key).copied().flatten();
                    if declaration
                        .and_then(|item| item.declaration.as_deref())
                        .is_some_and(|name| !self.visible(name))
                    {
                        continue;
                    }
                    let edge = Edge {
                        consumer: directory,
                        dependency: target,
                        source: "maven_dependency_tree",
                        declaration,
                    };
                    if impact {
                        reverse.entry(target).or_default().push(edge);
                    } else if !self.push_edge(edge, query, None, batch) {
                        return;
                    }
                }
            }
            if let Some(snapshot) = self.java
                && let Some(java) = module.java
            {
                if !snapshot.unresolved_dependencies(directory).is_empty()
                    || java.unresolved_entries != 0
                {
                    batch.reasons.insert("java_classpath_incomplete");
                }
                if let Some(targets) = snapshot.graph().dependencies(directory) {
                    for target in targets {
                        if !self.modules.contains_key(target.as_path()) {
                            continue;
                        }
                        let edge = Edge {
                            consumer: directory,
                            dependency: target,
                            source: "jdtls",
                            declaration: None,
                        };
                        if impact {
                            reverse.entry(target).or_default().push(edge);
                        } else if !self.push_edge(edge, query, None, batch) {
                            return;
                        }
                    }
                }
            }
        }
        if !impact {
            return;
        }
        let Some(name) = query.name.as_deref() else {
            batch.reasons.insert("module_name_required");
            return;
        };
        let mut seeds = self
            .modules
            .iter()
            .filter(|(_, module)| module.matches(name));
        let Some((&seed, _)) = seeds.next() else {
            batch.reasons.insert("module_not_found");
            return;
        };
        if seeds.next().is_some() {
            batch.reasons.insert("ambiguous_module");
            return;
        }
        // Filtering a global affected() result afterwards would bridge restricted modules.
        let mut pending = VecDeque::from([(seed, 0usize)]);
        let mut visited = BTreeSet::from([seed]);
        while let Some((current, distance)) = pending.pop_front() {
            for &edge in reverse.get(current).into_iter().flatten() {
                if visited.insert(edge.consumer) {
                    pending.push_back((edge.consumer, distance + 1));
                    if !self.push_edge(edge, query, Some(distance + 1), batch) {
                        return;
                    }
                }
            }
        }
    }

    fn push_edge(
        &self,
        edge: Edge,
        query: &Query,
        distance: Option<usize>,
        batch: &mut Batch,
    ) -> bool {
        let Some(consumer) = self.modules.get(edge.consumer) else {
            return true;
        };
        let Some(dependency) = self.modules.get(edge.dependency) else {
            return true;
        };
        let Some(target) = dependency.name() else {
            batch.reasons.insert("module_name_unavailable");
            return true;
        };
        if query.module.is_some() && query.module.as_deref() != consumer.name() {
            return true;
        }
        let mut row = if let Some(distance) = distance {
            Fact::new(
                "module_impact",
                consumer.name().unwrap_or("module"),
                edge.consumer,
                edge.source,
                "inferred",
            )
            .with("via", target)
            .with("distance", distance.to_string())
        } else {
            if query
                .name
                .as_deref()
                .is_some_and(|name| !dependency.matches(name))
            {
                return true;
            }
            Fact::new(
                "module_dependency",
                target,
                edge.consumer,
                edge.source,
                "resolved",
            )
        };
        if let Some(declaration) = edge.declaration {
            row.path = edge.consumer.join("pom.xml");
            row = row.with("scope", dependency_scope(&declaration.scope));
            self.declaration(&mut row, declaration, batch);
        }
        batch.push(consumer.fact(row))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{java_project::JavaCompilerSettings, maven::graph::MavenDependencyGraph};
    use anyhow::{Context as _, Result};

    fn dependency(coordinate: &str) -> MavenDependency {
        MavenDependency {
            coordinate: coordinate.into(),
            scope: "compile".into(),
            optional: false,
            exclusions: Vec::new(),
            declaration: None,
            declaration_line: None,
            origin: None,
            origin_line: None,
            children: Vec::new(),
        }
    }

    fn module(root: &Path, name: &str, tree: Vec<MavenDependency>) -> MavenModule {
        MavenModule {
            group_id: "g".into(),
            artifact_id: name.into(),
            version: "1".into(),
            packaging: "jar".into(),
            parent: None,
            modules: Vec::new(),
            repositories: vec!["internal-repository".into()],
            managed: Vec::new(),
            dependencies: Vec::new(),
            tree,
            plugins: Vec::new(),
            annotation_processing: Vec::new(),
            source_directory: Some(root.join(name).join("src/main/java")),
            test_source_directory: None,
            test_output_directory: None,
            resources: Vec::new(),
            test_resources: Vec::new(),
            output_directory: None,
        }
    }

    fn reactor(modules: Vec<MavenModule>) -> [Arc<MavenModel>; 1] {
        [Arc::new(MavenModel {
            modules,
            profiles: Vec::new(),
            graph: None,
        })]
    }

    fn query(operation: Operation, name: &str) -> Query {
        let mut query = Query::new(operation, "example".into());
        query.name = Some(name.into());
        query
    }

    #[test]
    fn selected_path_uses_direct_declaration_and_ignores_omitted_versions() -> Result<()> {
        let root = std::env::temp_dir();
        let mut api = dependency("g:api:1");
        api.children = vec![dependency("ext:lib:2"), dependency("ext:lib:jar:tests:2")];
        let mut app = module(&root, "app", vec![api, dependency("g:other:1")]);
        app.dependencies.push(MavenDependency {
            declaration: Some("g:app:1".into()),
            declaration_line: Some(7),
            origin: Some("g:platform:1".into()),
            origin_line: Some(11),
            ..dependency("g:api:1")
        });
        let modules = vec![app];
        let graph = MavenDependencyGraph::parse(
            &modules,
            r"g:app:jar:1
+- g:api:jar:1:compile
|  +- ext:lib:jar:2:compile
|  \- ext:lib:jar:tests:2:compile
\- g:other:jar:1:compile
   \- (ext:lib:jar:1:compile - omitted for conflict with 2)",
        )?;
        assert!(graph.is_complete(0));
        let reactors = [Arc::new(MavenModel {
            modules,
            profiles: Vec::new(),
            graph: Some(Arc::new(graph)),
        })];
        let build = Build::new(None, &reactors, |path| path.starts_with(&root));
        let batch = build.query(&root, &query(Operation::DependencyTree, "ext:lib:2"));
        assert!(batch.reasons.is_empty());
        assert_eq!(batch.rows.len(), 1);
        let row = batch.rows.first().context("selected path")?;
        assert_eq!(
            row.detail.get("chain").context("chain")?,
            "g:app:1 -> g:api:1 -> ext:lib:2"
        );
        assert_eq!(
            row.detail
                .get("version_source")
                .context("managed version")?,
            "g:platform:1"
        );
        assert_eq!(row.path, root.join("app/pom.xml"));
        assert_eq!(
            row.range.context("declaration")?.start,
            lsp::Position::new(6, 0)
        );
        assert!(row.related.is_none());
        assert!(
            build
                .query(&root, &query(Operation::DependencyImpact, "ext:lib:1"))
                .rows
                .is_empty()
        );
        assert_eq!(
            build
                .query(&root, &query(Operation::DependencyImpact, "ext:lib"))
                .rows
                .len(),
            2
        );
        assert!(
            build
                .query(&root, &query(Operation::DependencyTree, "ext:li"))
                .rows
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn impact_never_bridges_a_restricted_module_or_its_pom() -> Result<()> {
        let root = std::env::temp_dir();
        let mut api = dependency("g:api:1");
        api.children.push(dependency("g:base:1"));
        let reactors = reactor(vec![
            module(&root, "app", vec![api]),
            module(&root, "api", vec![dependency("g:base:1")]),
            module(&root, "base", Vec::new()),
        ]);
        let mut request = query(Operation::ModuleImpact, "base");
        request.module = Some("app".into());
        let build = Build::new(None, &reactors, |_| true);
        let batch = build.query(&root, &request);
        let row = batch.rows.first().context("transitive consumer")?;
        assert_eq!(row.detail.get("distance").context("distance")?, "2");
        assert_eq!(row.detail.get("via").context("via")?, "api");
        let coordinate = query(Operation::DependencyImpact, "g:base:1");
        assert_eq!(build.query(&root, &coordinate).rows.len(), 2);
        for denied in [root.join("api"), root.join("api/pom.xml")] {
            let build = Build::new(None, &reactors, |path| path != denied);
            assert!(build.query(&root, &request).rows.is_empty());
            assert!(build.query(&root, &coordinate).rows.is_empty());
            assert!(
                build
                    .query(&root, &query(Operation::ModuleDependencies, "api"))
                    .rows
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn inherited_declarations_require_a_unique_visible_model() -> Result<()> {
        let root = std::env::temp_dir();
        let mut app = module(&root, "app", vec![dependency("ext:lib:1")]);
        app.dependencies.push(MavenDependency {
            declaration: Some("g:parent:1".into()),
            declaration_line: Some(10),
            ..dependency("ext:lib:1")
        });
        app.managed.push(dependency("ext:unused:1"));
        let reactors = reactor(vec![module(&root, "parent", Vec::new()), app]);
        let build = Build::new(None, &reactors, |_| true);
        let request = query(Operation::DependencyTree, "ext:lib");
        let batch = build.query(&root, &request);
        assert!(batch.reasons.contains("maven_verbose_graph_unavailable"));
        let row = batch.rows.first().context("inherited")?;
        assert!(row.range.is_none());
        let (pom, range) = row.related.as_ref().context("parent")?;
        assert_eq!(pom, &root.join("parent/pom.xml"));
        assert_eq!(range.start, lsp::Position::new(9, 0));
        let effective = build.query(&root, &query(Operation::MavenModel, "app"));
        assert!(
            effective
                .rows
                .iter()
                .any(|row| row.kind == "managed_dependency")
        );
        assert!(
            effective
                .rows
                .iter()
                .flat_map(|row| row.detail.values())
                .all(|value| !value.contains("internal-repository"))
        );
        assert!(
            build
                .query(&root, &query(Operation::DependencyImpact, "ext:unused"))
                .rows
                .is_empty()
        );
        let restricted = Build::new(None, &reactors, |path| path != root.join("parent/pom.xml"));
        assert!(restricted.query(&root, &request).rows.is_empty());
        Ok(())
    }

    #[test]
    fn same_named_modules_and_missing_inputs_do_not_choose_a_seed() {
        let root = std::env::temp_dir();
        let mut other = module(&root, "second-root", Vec::new());
        other.group_id = "other".into();
        other.artifact_id = "api".into();
        let reactors = reactor(vec![
            module(&root, "app", vec![dependency("g:api:1")]),
            module(&root, "api", Vec::new()),
            other,
        ]);
        let build = Build::new(None, &reactors, |_| true);
        let modules = build.query(&root, &query(Operation::Modules, "api"));
        assert_eq!(modules.rows.len(), 2);
        let impact = build.query(&root, &query(Operation::ModuleImpact, "api"));
        assert!(impact.rows.is_empty() && impact.reasons.contains("ambiguous_module"));
        let exact = build.query(&root, &query(Operation::ModuleImpact, "g:api:1"));
        assert_eq!(exact.rows.len(), 1);
        let invalid = build.query(&root, &query(Operation::DependencyImpact, "ext:"));
        assert!(invalid.reasons.contains("dependency_coordinate_required"));
        let unavailable = Build::new(None, &[], |_| true)
            .query(&root, &Query::new(Operation::MavenModel, "example".into()));
        assert!(unavailable.reasons.contains("maven_model_unavailable"));
    }

    #[test]
    fn long_paths_are_reported_as_incomplete_instead_of_truncated() -> Result<()> {
        let root = std::env::temp_dir();
        let mut api = dependency(&format!("g:{}:1", "a".repeat(490)));
        api.children.push(dependency("other:library:2"));
        let reactors = reactor(vec![module(&root, "app", vec![api])]);
        let build = Build::new(None, &reactors, |_| true);
        let result = build.query(&root, &query(Operation::DependencyTree, "other:library"));
        assert!(result.reasons.contains("dependency_chain_too_long"));
        let row = result.rows.first().context("selected dependency")?;
        assert!(!row.detail.contains_key("chain"));
        assert_eq!(row.name, "other:library:2");
        Ok(())
    }

    #[test]
    fn sdk_only_projects_numeric_levels_and_runtime_relationship() {
        let root = std::env::temp_dir();
        let module = JavaModule {
            directory: root.clone(),
            name: Some("app".into()),
            kind: JavaProjectKind::Gradle,
            roots: Vec::new(),
            output: None,
            dependencies: Vec::new(),
            libraries: Vec::new(),
            compiler: JavaCompilerSettings {
                vm_location: Some(root.join("hidden-sdk-home-25")),
                source: Some("1.8".into()),
                compliance: Some("not-a-compiler-level".into()),
                target: Some("17".into()),
            },
            unresolved_entries: 0,
        };
        let row = sdk(&module, Some(&root));
        assert_eq!(
            row.detail,
            BTreeMap::from([
                ("runtime", "different".into()),
                ("source", "8".into()),
                ("target", "17".into())
            ])
        );
    }
}
