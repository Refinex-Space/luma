use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use quick_xml::{
    NsReader,
    events::Event,
    name::{Namespace, ResolveResult},
};
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MavenModel {
    pub modules: Vec<MavenModule>,
    pub profiles: Vec<MavenProfile>,
    pub graph: Option<Arc<super::graph::MavenDependencyGraph>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MavenModule {
    pub group_id: String,
    pub artifact_id: String,
    pub version: String,
    pub packaging: String,
    pub parent: Option<String>,
    pub modules: Vec<String>,
    pub repositories: Vec<String>,
    pub managed: Vec<MavenDependency>,
    pub dependencies: Vec<MavenDependency>,
    pub tree: Vec<MavenDependency>,
    pub plugins: Vec<MavenPlugin>,
    pub annotation_processing: Vec<MavenProcessing>,
    pub source_directory: Option<PathBuf>,
    pub test_source_directory: Option<PathBuf>,
    pub output_directory: Option<PathBuf>,
    pub test_output_directory: Option<PathBuf>,
    pub resources: Vec<PathBuf>,
    pub test_resources: Vec<PathBuf>,
}

impl MavenModel {
    /// Maven may list the aggregator after its children in build order.
    pub fn root_index(&self, directory: &Path) -> Option<usize> {
        if self.modules.len() == 1 {
            return Some(0);
        }
        let mut matches = self
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| module.directory() == Some(directory));
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }
}

impl MavenModule {
    /// Resolve only the paths Maven reported, without probing the filesystem.
    pub fn aggregated_directories<'a>(
        &'a self,
        base: &'a Path,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        self.modules.iter().filter_map(move |relative| {
            let mut path = base.to_owned();
            for part in Path::new(relative).components() {
                match part {
                    Component::Normal(segment) => path.push(segment),
                    Component::CurDir => {}
                    Component::ParentDir if path.pop() => {}
                    _ => return None,
                }
            }
            if path.ends_with("pom.xml") {
                path.pop();
            }
            Some(path)
        })
    }

    /// A custom output or source root need not be relative to the project at all.
    pub fn directory(&self) -> Option<&Path> {
        let candidates = [
            (self.output_directory.as_deref(), "target/classes", 2),
            (self.source_directory.as_deref(), "src/main/java", 3),
            (self.test_source_directory.as_deref(), "src/test/java", 3),
        ];
        let mut directories = candidates.into_iter().filter_map(|(path, suffix, count)| {
            path.filter(|path| path.is_absolute() && path.ends_with(suffix))?
                .ancestors()
                .nth(count)
        });
        let first = directories.next()?;
        directories.all(|path| path == first).then_some(first)
    }

    pub fn coordinate(&self) -> String {
        format!("{}:{}:{}", self.group_id, self.artifact_id, self.version)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MavenDependency {
    pub coordinate: String,
    pub scope: String,
    pub optional: bool,
    pub exclusions: Vec<String>,
    pub declaration: Option<String>,
    pub declaration_line: Option<u32>,
    pub origin: Option<String>,
    pub origin_line: Option<u32>,
    pub children: Vec<MavenDependency>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MavenPlugin {
    pub coordinate: String,
    pub goals: Vec<String>,
}

/// Effective compiler declarations, independent of whether a processor actually ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MavenProcessing {
    pub test: bool,
    pub generated: Option<PathBuf>,
    pub processors: Vec<String>,
    /// Direct processor coordinates only. An unresolved version leaves just group:artifact.
    pub path: Vec<String>,
    pub proc_mode: Option<String>,
    pub incomplete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MavenProfile {
    pub id: String,
    pub active: bool,
    pub source: String,
    pub module: Option<String>,
}

pub fn parse_reports(effective: &str, trees: &str, profiles: &str) -> Result<MavenModel> {
    ensure!(
        effective.len() <= 64 * 1024 * 1024
            && trees.len() <= 32 * 1024 * 1024
            && profiles.len() <= 4 * 1024 * 1024,
        "Maven report exceeds the size limit"
    );
    // Parser errors may quote the input, including interpolated properties and credentials.
    let mut modules =
        parse_effective(effective).map_err(|_| anyhow!("Invalid Maven effective POM"))?;
    let mut pending = BTreeMap::new();
    for module in &mut modules {
        ensure!(
            pending.insert(module.coordinate(), module).is_none(),
            "Duplicate Maven project"
        );
    }

    // -DappendOutput=true writes one JSON document per project, in execution order.
    for tree in serde_json::Deserializer::from_str(trees).into_iter::<TreeNode>() {
        let tree = tree.map_err(|_| anyhow!("Invalid Maven dependency tree"))?;
        let key = gav(&tree.group_id, &tree.artifact_id, &tree.version)?;
        let module = pending
            .remove(&key)
            .context("Unexpected Maven dependency tree")?;
        module.tree = tree.dependencies(0)?;
    }
    ensure!(pending.is_empty(), "Missing Maven dependency tree");
    Ok(MavenModel {
        graph: None,
        profiles: parse_profiles(profiles, &modules)?,
        modules,
    })
}

pub(super) fn identifier(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && value.len() <= 512
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "Invalid Maven identifier"
    );
    Ok(value)
}

pub(super) fn version(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && value.len() <= 512
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-+[],()".contains(&byte)),
        "Invalid Maven version"
    );
    Ok(value)
}

fn gav(group: &str, artifact: &str, revision: &str) -> Result<String> {
    Ok(format!(
        "{}:{}:{}",
        identifier(group)?,
        identifier(artifact)?,
        version(revision)?
    ))
}

pub(super) fn dependency_coordinate(
    group: &str,
    artifact: &str,
    revision: &str,
    kind: Option<&str>,
    classifier: Option<&str>,
) -> Result<String> {
    let kind = identifier(kind.unwrap_or("jar"))?;
    let group = identifier(group)?;
    let artifact = identifier(artifact)?;
    let revision = version(revision)?;
    match classifier.filter(|value| !value.is_empty()) {
        Some(classifier) => Ok(format!(
            "{group}:{artifact}:{kind}:{}:{revision}",
            identifier(classifier)?
        )),
        None if kind == "jar" => Ok(format!("{group}:{artifact}:{revision}")),
        None => Ok(format!("{group}:{artifact}:{kind}:{revision}")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TreeNode {
    group_id: String,
    artifact_id: String,
    version: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    classifier: Option<String>,
    scope: Option<String>,
    optional: Option<OptionalFlag>,
    #[serde(default)]
    children: Vec<TreeNode>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OptionalFlag {
    Boolean(bool),
    Text(String),
}

impl TreeNode {
    fn dependencies(self, depth: usize) -> Result<Vec<MavenDependency>> {
        ensure!(depth <= 48, "Maven dependency tree is too deep");
        self.children
            .into_iter()
            .map(|child| {
                Ok(MavenDependency {
                    coordinate: dependency_coordinate(
                        &child.group_id,
                        &child.artifact_id,
                        &child.version,
                        child.kind.as_deref(),
                        child.classifier.as_deref(),
                    )?,
                    scope: identifier(child.scope.as_deref().unwrap_or("compile"))?.to_owned(),
                    optional: match &child.optional {
                        Some(OptionalFlag::Boolean(flag)) => *flag,
                        Some(OptionalFlag::Text(text)) => text.parse()?,
                        None => false,
                    },
                    exclusions: Vec::new(),
                    declaration: None,
                    declaration_line: None,
                    origin: None,
                    origin_line: None,
                    children: child.dependencies(depth + 1)?,
                })
            })
            .collect()
    }
}

fn parse_profiles(report: &str, modules: &[MavenModule]) -> Result<Vec<MavenProfile>> {
    let mut projects = BTreeMap::new();
    for module in modules {
        let display = format!(
            "{}:{}:{}:{}",
            module.group_id, module.artifact_id, module.packaging, module.version
        );
        projects.insert(display, module.coordinate());
    }
    let mut profiles = Vec::new();
    let mut current = None;
    let mut seen = BTreeSet::new();
    for line in report.lines() {
        let line = line.trim();
        let line = line.strip_prefix("[INFO]").unwrap_or(line).trim_start();
        if let Some(project) = line.strip_prefix("Listing Profiles for Project: ") {
            current = Some(
                projects
                    .get(project)
                    .context("Unexpected Maven profile project")?,
            );
            continue;
        }
        let Some(profile) = line.strip_prefix("Profile Id: ") else {
            continue;
        };
        let (id, attributes) = profile
            .split_once(" (Active: ")
            .context("Invalid Maven profile")?;
        let (active, source) = attributes
            .strip_suffix(')')
            .and_then(|attributes| attributes.split_once(", Source: "))
            .context("Invalid Maven profile")?;
        let active = active.parse()?;
        identifier(id)?;
        ensure!(
            id.len() <= 256
                && !id.starts_with('-')
                && !matches!(id, "." | "..")
                && matches!(source, "pom" | "settings.xml" | "external"),
            "Invalid Maven profile"
        );
        if seen.insert((current, id, active, source)) {
            profiles.push(MavenProfile {
                id: id.to_owned(),
                active,
                source: source.to_owned(),
                module: current.cloned(),
            });
        }
    }
    Ok(profiles)
}

// Only retain fields at their specific locations. Plugin configuration, profiles and
// interpolated properties can contain both credentials and convincing model fragments.
fn allowed_children(name: &str) -> &'static [&'static str] {
    match name {
        "projects" => &["project"],
        "project" => &[
            "groupId",
            "artifactId",
            "version",
            "packaging",
            "parent",
            "modules",
            "repositories",
            "dependencyManagement",
            "dependencies",
            "build",
            "properties",
        ],
        "properties" => &["maven.compiler.proc"],
        "parent" => &["groupId", "artifactId", "version"],
        "modules" => &["module"],
        "repositories" => &["repository"],
        "repository" => &["id"],
        "dependencyManagement" => &["dependencies"],
        "dependencies" => &["dependency"],
        "dependency" => &[
            "groupId",
            "artifactId",
            "version",
            "type",
            "classifier",
            "scope",
            "optional",
            "exclusions",
        ],
        "exclusions" => &["exclusion"],
        "exclusion" => &["groupId", "artifactId"],
        "build" => &[
            "plugins",
            "directory",
            "sourceDirectory",
            "testSourceDirectory",
            "outputDirectory",
            "testOutputDirectory",
            "resources",
            "testResources",
        ],
        "resources" => &["resource"],
        "testResources" => &["testResource"],
        "resource" | "testResource" => &["directory"],
        "plugins" => &["plugin"],
        "plugin" => &[
            "groupId",
            "artifactId",
            "version",
            "executions",
            "configuration",
        ],
        "executions" => &["execution"],
        "execution" => &["goals", "phase", "configuration"],
        "goals" => &["goal"],
        "configuration" => &[
            "proc",
            "compilerArgument",
            "testCompilerArgument",
            "compilerArgs",
            "annotationProcessors",
            "annotationProcessorPaths",
            "generatedSourcesDirectory",
            "generatedTestSourcesDirectory",
        ],
        "compilerArgs" => &["arg"],
        "annotationProcessors" => &["annotationProcessor", "processor"],
        "annotationProcessorPaths" => &["path", "annotationProcessorPath", "dependency"],
        "path" | "annotationProcessorPath" => {
            &["groupId", "artifactId", "version", "type", "classifier"]
        }
        _ => &[],
    }
}

#[derive(Default)]
struct Field {
    name: &'static str,
    text: String,
    origin: Option<(String, u32)>,
    children: Vec<Field>,
    compiler_config: bool,
    overrides: bool,
    incomplete: bool,
}

pub(super) fn parse_effective(report: &str) -> Result<Vec<MavenModule>> {
    let mut reader = NsReader::from_str(report);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let mut modules = Vec::new();
    let mut stack: Vec<Field> = Vec::new();
    let mut field_count = 0;
    let mut closed = false;
    let mut declared = false;
    let mut after_dependency_field = false;
    loop {
        let (namespace, event) = reader.read_resolved_event()?;
        match event {
            Event::Start(tag) => {
                ensure!(!closed && stack.len() < 64 && tag.len() <= 16 * 1024);
                let mut overrides = false;
                for (index, attribute) in tag.attributes().enumerate() {
                    ensure!(index < 128);
                    let attribute = attribute?;
                    overrides |= attribute.key.as_ref() == b"combine.self"
                        && attribute.value.as_ref() == b"override";
                }
                let allowed = match stack.last_mut() {
                    None => &["projects", "project"][..],
                    Some(field) if field.name.is_empty() => &[],
                    Some(field) => {
                        let children = allowed_children(field.name);
                        if children.is_empty() {
                            ensure!(field.compiler_config);
                            field.incomplete = true;
                        }
                        children
                    }
                };
                let name = match namespace {
                    ResolveResult::Unbound
                    | ResolveResult::Bound(Namespace(
                        b"http://maven.apache.org/POM/4.0.0" | b"http://maven.apache.org/POM/4.1.0",
                    )) => allowed
                        .iter()
                        .copied()
                        .find(|name| name.as_bytes() == tag.local_name().as_ref()),
                    ResolveResult::Bound(_) => None,
                    ResolveResult::Unknown(_) => bail!("Undeclared namespace"),
                };
                // Maven writes the plugin identity before any configuration. Other plugins
                // can use these same keys with different shapes or sensitive values.
                let name = name.filter(|name| {
                    *name != "configuration"
                        || stack
                            .iter()
                            .rev()
                            .find(|field| field.name == "plugin")
                            .is_some_and(Field::is_compiler)
                });
                ensure!(name.is_some() || !stack.is_empty());
                if name.is_some() {
                    field_count += 1;
                    ensure!(field_count <= 500_000);
                }
                stack.push(Field {
                    name: name.unwrap_or_default(),
                    compiler_config: name == Some("configuration")
                        || stack.last().is_some_and(|field| field.compiler_config),
                    overrides,
                    ..Field::default()
                });
                after_dependency_field = false;
            }
            Event::End(_) => {
                let mut field = stack.pop().context("Unmatched end tag")?;
                closed = stack.is_empty();
                after_dependency_field = false;
                match field.name {
                    "project" => modules.push(field.module()?),
                    "projects" | "" => {}
                    name => {
                        let parent = stack.last_mut().context("Missing parent element")?;
                        if matches!(name, "arg" | "compilerArgument" | "testCompilerArgument")
                            && !field.text.trim().starts_with("-proc:")
                        {
                            continue;
                        }
                        after_dependency_field = parent.name == "dependency"
                            && matches!(name, "artifactId" | "groupId" | "version");
                        if !matches!(
                            name,
                            "module"
                                | "resource"
                                | "testResource"
                                | "repository"
                                | "dependency"
                                | "exclusion"
                                | "plugin"
                                | "execution"
                                | "goal"
                                | "arg"
                                | "path"
                                | "annotationProcessorPath"
                                | "annotationProcessor"
                                | "processor"
                        ) && parent.child(name).is_some()
                        {
                            ensure!(field.compiler_config);
                            parent.incomplete = true;
                            continue;
                        }
                        if field.compiler_config && field.incomplete {
                            field.text.clear();
                        }
                        parent.children.push(field);
                    }
                }
            }
            Event::Comment(comment) => {
                // The version can come from a different BOM than the dependency declaration.
                if after_dependency_field
                    && let Some(field) = stack
                        .last_mut()
                        .and_then(|parent| parent.children.last_mut())
                {
                    field.origin = dependency_origin(&comment.decode()?);
                }
                after_dependency_field = false;
            }
            Event::Text(text) => append_text(&mut stack, &text.decode()?)?,
            Event::CData(text) => {
                ensure!(!stack.is_empty());
                append_text(&mut stack, &text.decode()?)?;
                after_dependency_field = false;
            }
            Event::GeneralRef(reference) => {
                ensure!(!stack.is_empty());
                let mut buffer = [0; 4];
                let value = if let Some(character) = reference.resolve_char_ref()? {
                    character.encode_utf8(&mut buffer)
                } else {
                    quick_xml::escape::resolve_xml_entity(&reference.decode()?)
                        .context("Unknown XML entity")?
                };
                append_text(&mut stack, value)?;
                after_dependency_field = false;
            }
            Event::Decl(_) if !declared && stack.is_empty() && !closed => declared = true,
            Event::Eof => break,
            _ => bail!("Unexpected Maven XML event"),
        }
    }
    ensure!(closed && !modules.is_empty());
    Ok(modules)
}

fn append_text(stack: &mut [Field], value: &str) -> Result<()> {
    match stack.last_mut() {
        Some(field) if field.name.is_empty() => {}
        Some(field)
            if allowed_children(field.name).is_empty() || field.name == "annotationProcessors" =>
        {
            if field.text.len() + value.len() <= 4096 {
                field.text.push_str(value);
            } else {
                ensure!(field.compiler_config);
                field.incomplete = true;
            }
        }
        Some(field) if field.compiler_config => field.incomplete |= !value.trim().is_empty(),
        _ => ensure!(value.trim().is_empty()),
    }
    Ok(())
}

fn dependency_origin(comment: &str) -> Option<(String, u32)> {
    let (source, line) = comment.trim().rsplit_once(", line ")?;
    let line = line.parse::<u32>().ok()?;
    let mut parts = source.split(':');
    let coordinate = gav(parts.next()?, parts.next()?, parts.next()?).ok()?;
    (line > 0 && parts.next().is_none()).then_some((coordinate, line))
}

fn directory(value: &str) -> Result<&str> {
    let path = match value.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => {
            value.get(2..).context("Invalid drive")?
        }
        _ => value,
    };
    ensure!(
        !path.is_empty()
            && !path.starts_with("//")
            && path
                .chars()
                .all(|character| character.is_alphanumeric()
                    || " ._/\\-+()[]&,'".contains(character)),
        "Invalid Maven directory"
    );
    Ok(value)
}

impl Field {
    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|field| field.name == name)
    }

    fn list(&self, path: &[&str]) -> &[Self] {
        path.iter()
            .try_fold(self, |field, name| field.child(name))
            .map_or(&[], |field| field.children.as_slice())
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.child(name).map(|field| field.text.trim())
    }

    fn required(&self, name: &str) -> Result<&str> {
        self.value(name).context("Missing Maven field")
    }

    fn module(&self) -> Result<MavenModule> {
        let build = self.child("build");
        let build_path = |name| {
            build
                .and_then(|build| build.value(name))
                .map(directory)
                .transpose()
                .map(|path| path.map(PathBuf::from))
        };
        let resources = |name| {
            self.list(&["build", name])
                .iter()
                .filter_map(|resource| directory(resource.value("directory")?).ok())
                .map(PathBuf::from)
                .collect()
        };
        let dependencies = |path: &[&str]| {
            self.list(path)
                .iter()
                .map(Self::dependency)
                .collect::<Result<Vec<_>>>()
        };
        let mut module = MavenModule {
            group_id: identifier(self.required("groupId")?)?.to_owned(),
            artifact_id: identifier(self.required("artifactId")?)?.to_owned(),
            version: version(self.required("version")?)?.to_owned(),
            packaging: identifier(self.value("packaging").unwrap_or("jar"))?.to_owned(),
            parent: self
                .child("parent")
                .map(|parent| {
                    gav(
                        parent.required("groupId")?,
                        parent.required("artifactId")?,
                        parent.required("version")?,
                    )
                })
                .transpose()?,
            modules: self
                .list(&["modules"])
                .iter()
                .map(|field| directory(field.text.trim()).map(str::to_owned))
                .collect::<Result<_>>()?,
            repositories: self
                .list(&["repositories"])
                .iter()
                .filter_map(|field| identifier(field.value("id")?).ok().map(str::to_owned))
                .collect(),
            managed: dependencies(&["dependencyManagement", "dependencies"])?,
            dependencies: dependencies(&["dependencies"])?,
            tree: Vec::new(),
            plugins: self
                .list(&["build", "plugins"])
                .iter()
                .map(Self::plugin)
                .collect::<Result<_>>()?,
            annotation_processing: Vec::new(),
            source_directory: build_path("sourceDirectory")?,
            test_source_directory: build_path("testSourceDirectory")?,
            output_directory: build_path("outputDirectory")?,
            test_output_directory: build_path("testOutputDirectory")?,
            resources: resources("resources"),
            test_resources: resources("testResources"),
        };
        module.annotation_processing = self.annotation_processing(&module);
        Ok(module)
    }

    fn dependency(&self) -> Result<MavenDependency> {
        let exclusions = self
            .list(&["exclusions"])
            .iter()
            .map(|exclusion| {
                let group = exclusion.required("groupId")?;
                let artifact = exclusion.required("artifactId")?;
                if group != "*" {
                    identifier(group)?;
                }
                if artifact != "*" {
                    identifier(artifact)?;
                }
                Ok(format!("{group}:{artifact}"))
            })
            .collect::<Result<_>>()?;
        let origin = |name| self.child(name).and_then(|field| field.origin.as_ref());
        let declaration = origin("artifactId").or_else(|| origin("groupId"));
        let version = origin("version");
        Ok(MavenDependency {
            coordinate: dependency_coordinate(
                self.required("groupId")?,
                self.required("artifactId")?,
                self.required("version")?,
                self.value("type"),
                self.value("classifier"),
            )?,
            scope: identifier(self.value("scope").unwrap_or("compile"))?.to_owned(),
            optional: self.value("optional").unwrap_or("false").parse()?,
            exclusions,
            declaration: declaration.map(|(coordinate, _)| coordinate.clone()),
            declaration_line: declaration.map(|(_, line)| *line),
            origin: version.map(|(coordinate, _)| coordinate.clone()),
            origin_line: version.map(|(_, line)| *line),
            children: Vec::new(),
        })
    }

    fn plugin(&self) -> Result<MavenPlugin> {
        let group = identifier(self.value("groupId").unwrap_or("org.apache.maven.plugins"))?;
        let artifact = identifier(self.required("artifactId")?)?;
        let coordinate = match self.value("version") {
            Some(revision) => gav(group, artifact, revision)?,
            None => format!("{group}:{artifact}"),
        };
        let mut goals = Vec::new();
        let mut seen = BTreeSet::new();
        for execution in self.list(&["executions"]) {
            for goal in execution.list(&["goals"]) {
                let goal = identifier(goal.text.trim())?;
                if seen.insert(goal) {
                    goals.push(goal.to_owned());
                }
            }
        }
        Ok(MavenPlugin { coordinate, goals })
    }

    fn is_compiler(&self) -> bool {
        self.value("groupId").unwrap_or("org.apache.maven.plugins") == "org.apache.maven.plugins"
            && self.value("artifactId") == Some("maven-compiler-plugin")
    }

    fn annotation_processing(&self, module: &MavenModule) -> Vec<MavenProcessing> {
        let Some(plugin) = self
            .list(&["build", "plugins"])
            .iter()
            .find(|plugin| plugin.is_compiler())
        else {
            return Vec::new();
        };
        let version = plugin
            .value("version")
            .and_then(|value| semver::Version::parse(value).ok());
        let mut compiler = Compiler {
            module,
            directory: self
                .child("build")
                .and_then(|build| build.value("directory")),
            property: self
                .child("properties")
                .and_then(|properties| properties.value("maven.compiler.proc")),
            configuration: plugin.child("configuration"),
            managed: BTreeMap::new(),
            typed_dependencies: Vec::new(),
        };
        if version.as_ref().is_some_and(|version| version.major >= 4) {
            compiler.typed_dependencies = self
                .list(&["dependencies"])
                .iter()
                .zip(&module.dependencies)
                .filter_map(|(field, dependency)| {
                    matches!(
                        field.value("type"),
                        Some("processor" | "classpath-processor" | "modular-processor")
                    )
                    .then_some(dependency)
                })
                .collect();
        }
        // Since 3.12, direct processor versions use dependency management even if
        // annotationProcessorPathsUseDepMgmt is false. That flag is for transitives.
        if version.is_some_and(|version| version >= semver::Version::new(3, 12, 0)) {
            for dependency in &module.managed {
                if let Some(key) = super::graph::key(&dependency.coordinate)
                    && let Some((_, revision)) = dependency.coordinate.rsplit_once(':')
                {
                    compiler
                        .managed
                        .entry(key)
                        .and_modify(|existing| *existing = None)
                        .or_insert(Some(revision));
                }
            }
        }

        // Each execution can repeat the entire plugin configuration.
        const MAX_EXECUTIONS: usize = 64;
        let mut result = Vec::new();
        for (goal, test) in [("compile", false), ("testCompile", true)] {
            let mut executions = plugin
                .list(&["executions"])
                .iter()
                .filter(|execution| {
                    execution
                        .list(&["goals"])
                        .iter()
                        .any(|entry| entry.text.trim() == goal)
                })
                .peekable();
            if executions.peek().is_none()
                && module.packaging != "pom"
                && let Some(processing) = compiler.processing(test, None)
            {
                result.push(processing);
            }
            for execution in executions.by_ref().take(MAX_EXECUTIONS) {
                if execution.value("phase") == Some("none") {
                    continue;
                }
                if let Some(processing) =
                    compiler.processing(test, execution.child("configuration"))
                    && !result.contains(&processing)
                {
                    result.push(processing);
                }
            }
            if executions.next().is_some() {
                for entry in result.iter_mut().filter(|entry| entry.test == test) {
                    entry.incomplete = true;
                }
            }
        }
        result
    }
}

struct Compiler<'a> {
    module: &'a MavenModule,
    directory: Option<&'a str>,
    property: Option<&'a str>,
    configuration: Option<&'a Field>,
    managed: BTreeMap<String, Option<&'a str>>,
    typed_dependencies: Vec<&'a MavenDependency>,
}

impl Compiler<'_> {
    fn processing(&self, test: bool, execution: Option<&Field>) -> Option<MavenProcessing> {
        const MAX_ENTRIES: usize = 256;
        let defaults = self
            .configuration
            .filter(|_| !execution.is_some_and(|field| field.overrides));
        let parameter = |name: &str| {
            execution
                .and_then(|field| field.child(name))
                .or_else(|| defaults.and_then(|field| field.child(name)))
        };
        let mode = parameter("proc")
            .map(|field| field.text.trim())
            .or_else(|| {
                let argument = if test {
                    parameter("testCompilerArgument")
                } else {
                    None
                };
                argument
                    .or_else(|| parameter("compilerArgument"))
                    .or_else(|| parameter("compilerArgs")?.child("arg"))?
                    .text
                    .trim()
                    .strip_prefix("-proc:")
            })
            .or(self.property);
        let generated = parameter(if test {
            "generatedTestSourcesDirectory"
        } else {
            "generatedSourcesDirectory"
        });
        let names = parameter("annotationProcessors");
        let paths = parameter("annotationProcessorPaths");
        let mut processing = MavenProcessing {
            test,
            incomplete: execution.is_some_and(|field| field.incomplete)
                || defaults.is_some_and(|field| field.incomplete),
            ..Default::default()
        };
        if let Some(paths) = paths {
            processing.incomplete |=
                paths.incomplete || paths.children.is_empty() || paths.children.len() > MAX_ENTRIES;
            for entry in paths.children.iter().take(MAX_ENTRIES) {
                if let Some(coordinate) =
                    self.processor_coordinate(entry, &mut processing.incomplete)
                {
                    processing.path.push(coordinate);
                } else {
                    processing.incomplete = true;
                }
            }
        }
        for dependency in &self.typed_dependencies {
            if test || dependency.scope != "test" {
                if processing.path.len() >= MAX_ENTRIES {
                    processing.incomplete = true;
                    break;
                }
                processing.path.push(dependency.coordinate.clone());
            }
        }
        if paths.is_none()
            && names.is_none()
            && mode.is_none()
            && generated.is_none()
            && processing.path.is_empty()
        {
            return None;
        }
        if let Some(names) = names {
            processing.incomplete |= names.incomplete;
            let entries = names
                .children
                .iter()
                .map(|field| field.text.as_str())
                .chain(names.text.split(',').filter(|name| !name.trim().is_empty()));
            for (index, name) in entries.map(str::trim).enumerate() {
                if index >= MAX_ENTRIES {
                    processing.incomplete = true;
                    break;
                }
                if processor_name(name) {
                    processing.processors.push(name.to_owned());
                } else {
                    processing.incomplete = true;
                }
            }
            processing.incomplete |= processing.processors.is_empty();
        }
        if let Some(mode) = mode {
            if matches!(mode, "none" | "only" | "full") {
                processing.proc_mode = Some(mode.to_owned());
            } else {
                processing.incomplete = true;
            }
        }
        processing.generated = self.generated_directory(test, generated);
        processing.incomplete |= processing.generated.is_none();
        Some(processing)
    }

    fn processor_coordinate(&self, entry: &Field, incomplete: &mut bool) -> Option<String> {
        if entry.incomplete {
            return None;
        }
        let group = identifier(entry.value("groupId")?).ok()?;
        let artifact = identifier(entry.value("artifactId")?).ok()?;
        let kind = identifier(entry.value("type").unwrap_or("jar")).ok()?;
        let classifier = entry.value("classifier").filter(|value| !value.is_empty());
        let revision = entry.value("version").or_else(|| {
            let mut key = format!("{group}:{artifact}:{kind}");
            if let Some(classifier) = classifier {
                key.push(':');
                key.push_str(classifier);
            }
            self.managed.get(&key).copied().flatten()
        });
        if let Some(revision) = revision
            && let Ok(coordinate) =
                dependency_coordinate(group, artifact, revision, Some(kind), classifier)
        {
            Some(coordinate)
        } else {
            *incomplete = true;
            Some(format!("{group}:{artifact}"))
        }
    }

    fn generated_directory(&self, test: bool, configured: Option<&Field>) -> Option<PathBuf> {
        let root = self.module.directory()?;
        let path = match configured {
            Some(field) => root.join(directory(field.text.trim()).ok()?),
            None => root
                .join(directory(self.directory.unwrap_or("target")).ok()?)
                .join(if test {
                    "generated-test-sources/test-annotations"
                } else {
                    "generated-sources/annotations"
                }),
        };
        // A declared output directory must not turn the entire module or a source
        // tree into a generated root. Do not follow symlinks during model import.
        if path == root
            || !path.starts_with(root)
            || path.components().any(|part| part == Component::ParentDir)
            || [
                &self.module.source_directory,
                &self.module.test_source_directory,
            ]
            .into_iter()
            .flatten()
            .any(|source| source.starts_with(&path))
        {
            return None;
        }
        Some(path)
    }
}

fn processor_name(name: &str) -> bool {
    name.len() <= 512
        && name.contains('.')
        && name.split('.').all(|part| {
            let mut chars = part.chars();
            chars.next().is_some_and(|character| {
                character.is_alphabetic() || matches!(character, '_' | '$')
            }) && chars
                .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
        <groupId>com.example</groupId><artifactId>parent</artifactId>
        <version>1</version><packaging>pom</packaging><modules><module>app</module></modules>
    </project>"#;
    const TREE: &str = r#"{"groupId":"com.example","artifactId":"parent","version":"1",
        "type":"pom","scope":"","classifier":"","optional":"false"}"#;

    fn compiler_report(project: &str, plugins: &str) -> Result<MavenModule> {
        let effective = format!(
            r#"<project><groupId>com.example</groupId><artifactId>parent</artifactId>
              <version>1</version>{project}
              <build>
                <sourceDirectory>/fixture/src/main/java</sourceDirectory>
                <testSourceDirectory>/fixture/src/test/java</testSourceDirectory>
                <directory>/fixture/out</directory>
                <plugins>{plugins}</plugins>
              </build>
            </project>"#
        );
        let effective = if cfg!(windows) {
            effective.replace("/fixture", "C:/fixture")
        } else {
            effective
        };
        parse_reports(&effective, TREE, "")?
            .modules
            .pop()
            .context("Missing Maven module")
    }

    #[test]
    fn processing_separates_compiler_goals_and_preserves_effective_overrides() -> Result<()> {
        let plugin = r#"<plugin>
            <artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version>
            <executions>
              <execution><goals><goal>compile</goal></goals><configuration>
                <proc>only</proc>
                <annotationProcessors>
                  <annotationProcessor>org.mapstruct.ap.MappingProcessor</annotationProcessor>
                  <annotationProcessor>lombok.launch.AnnotationProcessorHider$AnnotationProcessor</annotationProcessor>
                </annotationProcessors>
              </configuration></execution>
              <execution><goals><goal>testCompile</goal></goals><configuration>
                <proc>none</proc>
                <annotationProcessorPaths><path>
                  <groupId>demo</groupId><artifactId>tests</artifactId><version>3</version>
                </path></annotationProcessorPaths>
                <generatedTestSourcesDirectory>test-generated</generatedTestSourcesDirectory>
              </configuration></execution>
            </executions>
            <configuration>
              <proc>full</proc>
              <annotationProcessorPaths>
                <path><groupId>org.mapstruct</groupId><artifactId>mapstruct-processor</artifactId></path>
                <dependency><groupId>demo</groupId><artifactId>processor</artifactId><classifier>apt</classifier></dependency>
                <annotationProcessorPath><groupId>demo</groupId><artifactId>processor</artifactId><version>8</version></annotationProcessorPath>
              </annotationProcessorPaths>
              <generatedSourcesDirectory>/fixture/apt</generatedSourcesDirectory>
              <compilerArgs><arg>-Atoken=private-value</arg></compilerArgs>
            </configuration>
          </plugin>"#;
        let module = compiler_report(
            r#"<dependencyManagement><dependencies>
                <dependency><groupId>org.mapstruct</groupId><artifactId>mapstruct-processor</artifactId><version>1.6.3</version></dependency>
                <dependency><groupId>demo</groupId><artifactId>processor</artifactId><version>4</version></dependency>
                <dependency><groupId>demo</groupId><artifactId>processor</artifactId><classifier>apt</classifier><version>5</version></dependency>
              </dependencies></dependencyManagement>"#,
            plugin,
        )?;
        let [main, test] = module.annotation_processing.as_slice() else {
            bail!("Expected two independent compiler configurations")
        };
        let root = module.directory().context("Missing module directory")?;
        assert!(!main.test && test.test);
        assert_eq!(main.generated, Some(root.join("apt")));
        assert_eq!(test.generated, Some(root.join("test-generated")));
        assert_eq!(main.proc_mode.as_deref(), Some("only"));
        assert_eq!(test.proc_mode.as_deref(), Some("none"));
        assert_eq!(
            main.path,
            [
                "org.mapstruct:mapstruct-processor:1.6.3",
                "demo:processor:jar:apt:5",
                "demo:processor:8",
            ]
        );
        assert_eq!(
            main.processors,
            [
                "org.mapstruct.ap.MappingProcessor",
                "lombok.launch.AnnotationProcessorHider$AnnotationProcessor",
            ]
        );
        assert_eq!(test.path, ["demo:tests:3"]);
        assert!(test.processors.is_empty());
        assert!(!main.incomplete && !test.incomplete);
        assert!(!format!("{module:?}").contains("private-value"));
        Ok(())
    }

    #[test]
    fn processing_preserves_unknown_versions_and_goal_specific_defaults() -> Result<()> {
        let plugin = r#"<plugin><artifactId>maven-compiler-plugin</artifactId><version>3.11.0</version>
            <configuration>
              <annotationProcessorPaths>
                <path><groupId>demo</groupId><artifactId>apt</artifactId></path>
                <path><groupId>demo</groupId><artifactId>unresolved</artifactId><version>&#36;{private-value}</version></path>
              </annotationProcessorPaths>
            </configuration>
        </plugin>"#;
        let project = r#"<properties><maven.compiler.proc>full</maven.compiler.proc></properties>
          <dependencyManagement><dependencies>
            <dependency><groupId>demo</groupId><artifactId>apt</artifactId><version>1</version></dependency>
          </dependencies></dependencyManagement>"#;
        let module = compiler_report(project, plugin)?;
        let [main, test] = module.annotation_processing.as_slice() else {
            bail!("Missing plugin defaults")
        };
        let root = module.directory().context("Missing module directory")?;
        assert_eq!(main.path, ["demo:apt", "demo:unresolved"]);
        assert_eq!(main.path, test.path);
        assert_eq!(main.proc_mode.as_deref(), Some("full"));
        assert_eq!(
            main.generated,
            Some(root.join("out/generated-sources/annotations"))
        );
        assert_eq!(
            test.generated,
            Some(root.join("out/generated-test-sources/test-annotations"))
        );
        assert!(main.incomplete && test.incomplete);
        assert!(!format!("{module:?}").contains("private-value"));
        Ok(())
    }

    #[test]
    fn processing_ignores_unrelated_plugins_classpath_dependencies_and_disabled_executions()
    -> Result<()> {
        let project = r#"<dependencies><dependency>
            <groupId>org.projectlombok</groupId><artifactId>lombok</artifactId><version>1.18.44</version>
        </dependency></dependencies>"#;
        let plugins = r#"
          <plugin><groupId>other</groupId><artifactId>maven-compiler-plugin</artifactId>
            <configuration><proc><nested>private-value</nested></proc></configuration>
          </plugin>
          <plugin><artifactId>maven-compiler-plugin</artifactId>
            <executions>
              <execution><phase>none</phase><goals><goal>compile</goal></goals>
                <configuration><proc>only</proc></configuration>
              </execution>
              <execution><goals><goal>help</goal></goals>
                <configuration><proc>only</proc></configuration>
              </execution>
            </executions>
            <configuration>
              <compilerArgs><arg>-Apassword=private-value</arg></compilerArgs>
              <x:proc xmlns:x="urn:other">full</x:proc>
            </configuration>
          </plugin>"#;
        for plugins in ["", plugins] {
            let module = compiler_report(project, plugins)?;
            assert!(module.annotation_processing.is_empty());
            assert!(!format!("{module:?}").contains("private-value"));
        }
        Ok(())
    }

    #[test]
    fn processing_requires_typed_maven_four_dependencies_not_a_matching_version() -> Result<()> {
        let project = r#"<dependencies>
            <dependency><groupId>demo</groupId><artifactId>ordinary</artifactId><version>processor</version></dependency>
            <dependency><groupId>demo</groupId><artifactId>model</artifactId><version>1</version><type>classpath-processor</type></dependency>
            <dependency><groupId>demo</groupId><artifactId>tests</artifactId><version>2</version><scope>test</scope><type>modular-processor</type></dependency>
          </dependencies>"#;
        let plugin = r#"<plugin><artifactId>maven-compiler-plugin</artifactId><version>4.0.0-beta-3</version></plugin>"#;
        let module = compiler_report(project, plugin)?;
        let [main, test] = module.annotation_processing.as_slice() else {
            bail!("Missing typed processor dependencies")
        };
        assert_eq!(main.path, ["demo:model:classpath-processor:1"]);
        assert_eq!(
            test.path,
            [
                "demo:model:classpath-processor:1",
                "demo:tests:modular-processor:2"
            ]
        );
        assert!(
            compiler_report(project, &plugin.replace("4.0.0-beta-3", "3.14.1"))?
                .annotation_processing
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn processing_rejects_unsafe_roots_unresolved_names_and_unrelated_compiler_arguments()
    -> Result<()> {
        let plugin = r#"<plugin><artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version>
            <configuration>
              <compilerArgs><arg>-proc:none</arg><arg>-Apassword=private-value</arg></compilerArgs>
              <annotationProcessors><annotationProcessor>-Apassword=private-value</annotationProcessor></annotationProcessors>
              <generatedSourcesDirectory>../private-value</generatedSourcesDirectory>
              <generatedTestSourcesDirectory>/fixture/src</generatedTestSourcesDirectory>
            </configuration>
            <executions>
              <execution><goals><goal>compile</goal></goals>
                <configuration combine.self="override">
                  <proc>only</proc><generatedSourcesDirectory>/fixture</generatedSourcesDirectory>
                  <annotationProcessors>demo.Valid, demo.Other</annotationProcessors>
                </configuration>
              </execution>
              <execution><goals><goal>compile</goal><goal>testCompile</goal></goals></execution>
            </executions>
          </plugin>"#;
        let module = compiler_report("", plugin)?;
        let [first, main, test] = module.annotation_processing.as_slice() else {
            bail!("Expected separate processing executions")
        };
        assert_eq!(first.processors, ["demo.Valid", "demo.Other"]);
        assert_eq!(first.proc_mode.as_deref(), Some("only"));
        assert!(main.processors.is_empty() && test.processors.is_empty());
        assert_eq!(main.proc_mode.as_deref(), Some("none"));
        assert_eq!(main.proc_mode, test.proc_mode);
        assert!(
            module
                .annotation_processing
                .iter()
                .all(|entry| entry.incomplete && entry.generated.is_none())
        );
        assert!(!format!("{module:?}").contains("private-value"));
        Ok(())
    }

    #[test]
    fn matches_reactor_in_effective_order_and_preserves_profile_context() -> Result<()> {
        let effective = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <projects>{PROJECT}
              <project xmlns="http://maven.apache.org/POM/4.0.0">
                <parent><groupId>com.example</groupId><artifactId>parent</artifactId><version>1</version></parent>
                <groupId>com.example</groupId><artifactId>app</artifactId><version>1</version>
                <dependencyManagement><dependencies><dependency>
                  <groupId>org.junit.jupiter</groupId><artifactId>junit-jupiter</artifactId>
                  <version>5.8.2</version>  <!-- org.junit:junit-bom:5.8.2, line 70 -->
                </dependency></dependencies></dependencyManagement>
                <dependencies><dependency>
                  <groupId>org.junit.jupiter</groupId> <!-- com.example:app:1, line 12 -->
                  <artifactId>junit-jupiter</artifactId>
                  <version>5.8.2</version>  <!-- org.junit:junit-bom:5.8.2, line 70 -->
                  <scope>test</scope> <!-- com.example:app:1, line 14 -->
                  <optional>true</optional>
                  <exclusions><exclusion><groupId>org.example</groupId><artifactId>*</artifactId></exclusion></exclusions>
                </dependency></dependencies>
              </project>
            </projects>"#
        );
        let child = r#"{"groupId":"com.example","artifactId":"app","version":"1","children":[
            {"groupId":"org.junit.jupiter","artifactId":"junit-jupiter","version":"5.8.2",
             "type":"jar","scope":"test","optional":"true","children":[
                {"groupId":"org.example","artifactId":"transitive","version":"2","classifier":"tests","optional":false}
             ]}
        ]}"#;
        let profiles = "[INFO] Listing Profiles for Project: com.example:parent:pom:1
            Profile Id: development (Active: true, Source: pom)
            Profile Id: development (Active: true, Source: pom)
            Listing Profiles for Project: com.example:app:jar:1
            Profile Id: development (Active: false, Source: pom)
            Profile Id: shared (Active: true, Source: settings.xml)";
        let model = parse_reports(&effective, &format!("{child}{TREE}"), profiles)?;
        let [parent, app] = model.modules.as_slice() else {
            bail!("Expected a parent and child")
        };
        assert_eq!(parent.modules, ["app"]);
        assert!(parent.tree.is_empty());
        assert_eq!(app.parent, Some(parent.coordinate()));
        assert_eq!(app.packaging, "jar");
        let managed = app.managed.first().context("Missing managed dependency")?;
        assert_eq!(managed.origin.as_deref(), Some("org.junit:junit-bom:5.8.2"));
        assert_eq!(managed.scope, "compile");
        let dependency = app.dependencies.first().context("Missing dependency")?;
        assert_eq!(dependency.origin, managed.origin);
        assert_eq!(dependency.declaration.as_deref(), Some("com.example:app:1"));
        assert_eq!(
            (dependency.declaration_line, dependency.origin_line),
            (Some(12), Some(70))
        );
        assert_eq!(dependency.exclusions, ["org.example:*"]);
        assert!(dependency.optional);
        let direct = app.tree.first().context("Missing direct dependency")?;
        assert_eq!(direct.coordinate, dependency.coordinate);
        assert_eq!(direct.scope, "test");
        assert!(direct.optional);
        let nested = direct
            .children
            .first()
            .context("Missing transitive dependency")?;
        assert_eq!(nested.coordinate, "org.example:transitive:jar:tests:2");
        let [root_profile, app_profile, shared] = model.profiles.as_slice() else {
            bail!("Expected three module profiles")
        };
        assert!(root_profile.active && !app_profile.active && shared.active);
        assert_eq!(root_profile.module, Some(parent.coordinate()));
        assert_eq!(app_profile.module, Some(app.coordinate()));
        assert_eq!(shared.source, "settings.xml");
        Ok(())
    }

    #[test]
    fn projects_only_allowed_fields_and_keeps_paths_and_execution_goals() -> Result<()> {
        let effective = r#"<m:project xmlns:m="http://maven.apache.org/POM/4.0.0" xmlns:x="urn:other">
            <m:groupId>com.example</m:groupId><m:artifactId>parent</m:artifactId>
            <m:version>1</m:version><x:version>private-value</x:version>
            <properties><password>private-value</password></properties>
            <profiles><profile><dependencies><dependency/></dependencies></profile></profiles>
            <repositories><repository><url>https://private-value.invalid</url></repository></repositories>
            <dependencies><dependency>
                <groupId>some</groupId><artifactId>archive</artifactId><type>zip</type>
                <version>1</version> <!-- https://private-value.invalid, line 1 -->
            </dependency></dependencies>
            <build>
                <sourceDirectory>/app/A &amp; B/src</sourceDirectory>
                <testSourceDirectory><![CDATA[/app/src/test]]></testSourceDirectory>
                <outputDirectory>C:\work\target\class&#101;s</outputDirectory>
                <testOutputDirectory>/app/out/tests</testOutputDirectory>
                <resources>
                    <resource><directory>/app/conf</directory><targetPath>private-value</targetPath></resource>
                    <resource><directory>/app/assets</directory></resource>
                </resources>
                <testResources><testResource><directory>/app/fixtures</directory></testResource></testResources>
                <pluginManagement><plugins><plugin/></plugins></pluginManagement>
                <plugins><plugin>
                    <artifactId>maven-compiler-plugin</artifactId><version>3.10.1</version>
                    <executions><execution><goals><goal>compile</goal></goals></execution></executions>
                    <configuration><goals><goal>private-value</goal></goals></configuration>
                </plugin></plugins>
            </build>
        </m:project>"#;
        let tree = TREE.replace('{', r#"{"repository":"private-value","#);
        let model = parse_reports(effective, &tree, "[INFO] private-value")?;
        assert!(!format!("{model:?}").contains("private-value"));
        assert!(model.profiles.is_empty());
        let module = model.modules.first().context("Missing project")?;
        assert_eq!(
            module.source_directory,
            Some(PathBuf::from("/app/A & B/src"))
        );
        assert_eq!(
            module.test_source_directory,
            Some(PathBuf::from("/app/src/test"))
        );
        assert_eq!(
            module.output_directory,
            Some(PathBuf::from(r"C:\work\target\classes"))
        );
        assert_eq!(
            module.test_output_directory.as_deref(),
            Some(Path::new("/app/out/tests"))
        );
        assert_eq!(
            module.resources,
            [PathBuf::from("/app/conf"), PathBuf::from("/app/assets")]
        );
        assert_eq!(module.test_resources, [PathBuf::from("/app/fixtures")]);
        let plugin = module.plugins.first().context("Missing plugin")?;
        assert_eq!(
            plugin.coordinate,
            "org.apache.maven.plugins:maven-compiler-plugin:3.10.1"
        );
        assert_eq!(plugin.goals, ["compile"]);
        let dependency = module.dependencies.first().context("Missing dependency")?;
        assert_eq!(dependency.coordinate, "some:archive:zip:1");
        assert_eq!(dependency.origin, None);
        Ok(())
    }

    #[test]
    fn rejects_missing_duplicate_stale_and_malformed_reports() {
        for report in [
            "".to_owned(),
            "<projects/>".to_owned(),
            "<project>".to_owned(),
            format!("{PROJECT}{PROJECT}"),
            format!("<projects>{PROJECT}{PROJECT}</projects>"),
            PROJECT.replace("</project>", "<version>1</version></project>"),
            PROJECT.replace("</project>", "</projects>"),
            PROJECT.replace("http://maven.apache.org/POM/4.0.0", "urn:other"),
        ] {
            assert!(parse_reports(&report, TREE, "").is_err());
        }
        for report in [
            "".to_owned(),
            "[]".to_owned(),
            format!("{TREE}{TREE}"),
            format!("{TREE}{{"),
            TREE.replace("com.example", "other"),
            TREE.replace("\"1\"", "\"2\""),
        ] {
            assert!(parse_reports(PROJECT, &report, "").is_err());
        }
        assert!(
            parse_reports(
                PROJECT,
                TREE,
                "Listing Profiles for Project: other:parent:pom:1"
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_unsafe_reports_without_echoing_values() -> Result<()> {
        let dtd =
            format!(r#"<!DOCTYPE project [<!ENTITY e SYSTEM "file:///private-value">]>{PROJECT}"#);
        let url = PROJECT.replace("app", "https://private-value.invalid");
        let unknown = PROJECT.replace("app", "&private-value;");
        let nested = PROJECT.replace("app", "<password>private-value</password>");
        for (xml, tree, profiles) in [
            (dtd.as_str(), TREE, ""),
            (url.as_str(), TREE, ""),
            (unknown.as_str(), TREE, ""),
            (nested.as_str(), TREE, ""),
            (PROJECT, r#"{"version":"private-value"}"#, ""),
            (
                PROJECT,
                TREE,
                "Profile Id: dev (Active: true, Source: private-value)",
            ),
            (
                PROJECT,
                TREE,
                "Profile Id: -private-value (Active: true, Source: pom)",
            ),
        ] {
            let error = parse_reports(xml, tree, profiles)
                .err()
                .context("Unsafe report accepted")?;
            assert!(!format!("{error:#}").contains("private-value"));
        }
        let deep_xml = PROJECT.replace(
            "</project>",
            &format!("{}{}</project>", "<x>".repeat(64), "</x>".repeat(64)),
        );
        assert!(parse_reports(&deep_xml, TREE, "").is_err());
        let mut deep_tree = TREE.to_owned();
        for _ in 0..50 {
            deep_tree = TREE.replace('}', &format!(",\"children\":[{deep_tree}]}}"));
        }
        assert!(parse_reports(PROJECT, &deep_tree, "").is_err());
        assert!(parse_reports(PROJECT, TREE, &" ".repeat(4 * 1024 * 1024 + 1)).is_err());
        Ok(())
    }
}
