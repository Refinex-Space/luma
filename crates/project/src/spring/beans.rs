use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use lsp::{Position, Range};
use serde::Deserialize;
use serde_json::Value;

use crate::java_project::{JavaModule, JavaProjectSnapshot, JavaRootKind, parse_java_uri};

const BEAN: &str = "org.springframework.context.annotation.Bean";
const PROFILE: &str = "org.springframework.context.annotation.Profile";
const VALUE: &str = "org.springframework.beans.factory.annotation.Value";
const OBJECT: &str = "java.lang.Object";
const PROPERTIES: &str = "org.springframework.boot.context.properties.ConfigurationProperties";

pub(crate) fn bean_name(value: &str) -> bool {
    value.len() <= 512 && value.split(['.', '-']).all(crate::java_project::identifier)
}

#[derive(Clone, Default)]
pub struct BeanIndex {
    pub revision: u64,
    pub beans: Vec<Bean>,
    pub omitted: usize,
    pub(super) sites: super::graph::SiteCache,
    dependencies: BTreeMap<String, BTreeMap<String, Visibility>>,
    properties: Vec<Property>,
    configuration_sources: BTreeSet<PathBuf>,
    definitions: BTreeMap<String, Vec<usize>>,
    references: BTreeMap<String, Vec<(usize, usize)>>,
}

#[derive(Clone, Default)]
pub(super) struct Visibility {
    production: bool,
    test_sources: bool,
}

fn dependencies<'a>(
    module: &'a JavaModule,
    resolve: impl Fn(&JavaModule, &str) -> Option<&'a JavaModule>,
) -> BTreeMap<String, Visibility> {
    let mut visibility = BTreeMap::<String, Visibility>::new();
    let mut visited = BTreeSet::new();
    let mut pending = vec![(module, false, true)];
    while let Some((owner, test_only, include_tests)) = pending.pop() {
        // Follow the same source-set restrictions as the classpath bridge, including paths
        // through non-Spring modules. Different paths may grant different visibility.
        if !visited.insert((&owner.directory, test_only, include_tests)) {
            continue;
        }
        for reference in &owner.dependencies {
            let test = reference.test || reference.scope.as_deref() == Some("test");
            if test && !include_tests {
                continue;
            }
            let Some(target) = resolve(owner, &reference.project) else {
                continue;
            };
            let test_only = test_only || test;
            let include_tests = include_tests && !reference.without_test_code;
            let access = visibility.entry(reference.project.clone()).or_default();
            access.production |= !test_only;
            access.test_sources |= include_tests;
            pending.push((target, test_only, include_tests));
        }
    }
    visibility
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Property {
    pub name: String,
    pub ty: String,
    pub location: Location,
    pub module: String,
    pub test: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireProperty {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    range: Range,
    #[serde(rename = "contentHash")]
    _content_hash: Option<String>,
    #[serde(default)]
    children: Vec<Value>,
}

impl Property {
    fn from_child(child: Value, owner: &Bean, prefix: &str) -> Option<Self> {
        // ConfigPropertyIndexElement has a field range in its parent's document and no URI.
        // MVC mappings, nested beans and other index children must never become completions.
        let field = serde_json::from_value::<WireProperty>(child).ok()?;
        let suffix = field.name.strip_prefix(prefix)?;
        if !field.children.is_empty()
            || suffix.is_empty()
            || suffix.contains('.')
            || !field.name.chars().all(|character| {
                character.is_alphanumeric() || matches!(character, '.' | '-' | '_')
            })
            || field.ty.trim().is_empty()
            || field.ty.chars().any(char::is_control)
        {
            return None;
        }
        Some(Self {
            module: owner.module.clone(),
            test: owner.test,
            name: field.name,
            ty: field.ty,
            location: Location::checked(owner.location.path.clone(), field.range).ok()?,
        })
    }
}

#[derive(Clone)]
pub struct Bean {
    pub module: String,
    pub name: String,
    pub ty: String,
    pub location: Location,
    pub aliases: Vec<String>,
    pub supertypes: Vec<String>,
    pub annotations: Vec<Annotation>,
    pub injections: Vec<Injection>,
    pub qualifiers: Vec<String>,
    pub profiles: Vec<String>,
    pub conditional: bool,
    pub primary: bool,
    pub factory: bool,
    pub declared_by: Option<Location>,
    pub configuration: bool,
    pub auto_configuration: bool,
    pub boot: bool,
    pub test: bool,
}

#[derive(Clone)]
pub struct Injection {
    pub name: String,
    pub ty: String,
    pub location: Location,
    pub annotations: Vec<Annotation>,
    pub qualifiers: Vec<String>,
    pub value: bool,
    pub(super) module: String,
    pub(super) test: bool,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Annotation {
    #[serde(rename = "annotationName", default)]
    pub name: String,
    #[serde(rename = "annotationType")]
    pub ty: String,
    #[serde(rename = "isMetaAnnotation", default)]
    pub meta: bool,
    pub location: Option<Location>,
    #[serde(default)]
    pub attributes: BTreeMap<String, Vec<AttributeValue>>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct AttributeValue {
    pub name: String,
    pub location: Option<Location>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "WireLocation")]
pub struct Location {
    pub path: PathBuf,
    pub range: Range,
}

#[derive(Deserialize)]
struct WireLocation {
    uri: String,
    range: Range,
}

impl TryFrom<WireLocation> for Location {
    type Error = &'static str;

    fn try_from(WireLocation { uri, range }: WireLocation) -> Result<Self, Self::Error> {
        let path = parse_java_uri(&uri)
            .filter(|uri| uri.scheme() == "file")
            .and_then(|uri| uri.to_file_path().ok())
            .ok_or("Invalid Spring source URI")?;
        Self::checked(path, range)
    }
}

impl Location {
    fn checked(path: PathBuf, range: Range) -> Result<Self, &'static str> {
        let valid = |position: Position| {
            position.line <= i32::MAX as u32 && position.character <= i32::MAX as u32
        };
        if !valid(range.start) || !valid(range.end) || range.end < range.start {
            return Err("Invalid Spring source range");
        }
        Ok(Self { path, range })
    }

    fn contains(&self, path: &Path, position: Position) -> bool {
        self.path == path
            && (position == self.range.start
                || (self.range.start..self.range.end).contains(&position))
    }

    pub(super) fn hit(&self, annotations: &[Annotation], path: &Path, position: Position) -> bool {
        self.contains(path, position)
            || annotations.iter().any(|annotation| {
                annotation
                    .location
                    .as_ref()
                    .is_some_and(|location| location.contains(path, position))
            })
    }
}

#[derive(Deserialize)]
struct Symbol {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    location: Location,
    #[serde(default)]
    annotations: Vec<Annotation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireBean {
    #[serde(flatten)]
    symbol: Symbol,
    is_interface: Option<bool>,
    #[serde(default)]
    is_configuration: bool,
    #[serde(default)]
    supertypes: Vec<String>,
    #[serde(default)]
    injection_points: Vec<Value>,
    #[serde(default)]
    children: Vec<Value>,
}

impl Symbol {
    fn valid(&self, file: &Path) -> bool {
        let same_file = |location: &Location| location.path == file;
        self.location.path == file
            && !self.name.trim().is_empty()
            && !self.ty.trim().is_empty()
            && self.annotations.iter().all(|annotation| {
                annotation.location.as_ref().is_none_or(same_file)
                    && annotation
                        .attributes
                        .values()
                        .flatten()
                        .all(|attribute| attribute.location.as_ref().is_none_or(same_file))
            })
    }
}

fn values(
    annotations: &[Annotation],
    matches: impl Fn(&str) -> bool,
    keys: &[&str],
) -> Vec<String> {
    let mut result = Vec::new();
    for annotation in annotations
        .iter()
        .filter(|annotation| matches(&annotation.ty))
    {
        for key in keys {
            for value in annotation.attributes.get(*key).into_iter().flatten() {
                if !value.name.is_empty() && !result.contains(&value.name) {
                    result.push(value.name.clone());
                }
            }
        }
    }
    result
}

fn qualifiers(annotations: &[Annotation]) -> Vec<String> {
    values(
        annotations,
        |ty| {
            matches!(
                ty,
                "org.springframework.beans.factory.annotation.Qualifier"
                    | "jakarta.inject.Named"
                    | "javax.inject.Named"
            )
        },
        &["value"],
    )
}

impl Bean {
    pub(super) fn has_configuration_bindings(&self) -> bool {
        !self.test && !self.factory && (
            self.injections.iter().any(|point| point.value)
                || self.annotations.iter().any(|annotation| matches!(
                    annotation.ty.as_str(),
                    PROPERTIES
                        | "org.springframework.boot.context.properties.EnableConfigurationProperties"
                        | "org.springframework.context.annotation.PropertySource"
                        | "org.springframework.context.annotation.PropertySources"
                ))
        )
    }

    fn from_wire(module: &str, test: bool, wire: WireBean, omitted: &mut usize) -> Self {
        let Symbol {
            name,
            ty,
            location,
            annotations,
        } = wire.symbol;
        let has = |ty: &str| annotations.iter().any(|annotation| annotation.ty == ty);
        let factory = has(BEAN);
        let configuration =
            wire.is_configuration || has("org.springframework.context.annotation.Configuration");
        let auto_configuration = has("org.springframework.boot.autoconfigure.AutoConfiguration");
        let boot = !factory
            && wire.is_interface != Some(true)
            && (has("org.springframework.boot.autoconfigure.SpringBootApplication")
                || has("org.springframework.boot.SpringBootConfiguration")
                || (configuration
                    && has("org.springframework.boot.autoconfigure.EnableAutoConfiguration")));
        let conditional = auto_configuration
            || has(PROFILE)
            || has("org.springframework.context.annotation.Conditional")
            || annotations.iter().any(|annotation| {
                annotation
                    .ty
                    .starts_with("org.springframework.boot.autoconfigure.condition.ConditionalOn")
            });
        let mut aliases = values(&annotations, |ty| ty == BEAN, &["name", "value"]);
        aliases.retain(|alias| alias != &name);

        let mut supertypes = wire.supertypes;
        // Spring Tools removes Object from concrete classes on the wire.
        if wire.is_interface == Some(false) {
            supertypes.push(OBJECT.into());
        }
        supertypes.retain(|parent| !parent.is_empty() && parent != &ty);
        supertypes.sort_unstable();
        supertypes.dedup();

        let mut injections: Vec<Injection> = Vec::new();
        for entry in wire.injection_points {
            let Ok(point) = serde_json::from_value::<Symbol>(entry) else {
                *omitted += 1;
                continue;
            };
            if !point.valid(&location.path) {
                *omitted += 1;
                continue;
            }
            // A sole annotated constructor can appear twice, once without the method annotations.
            if let Some(existing) = injections.iter_mut().find(|other| {
                other.location == point.location && other.name == point.name && other.ty == point.ty
            }) {
                for annotation in point.annotations {
                    if !existing.annotations.contains(&annotation) {
                        existing.annotations.push(annotation);
                    }
                }
                existing.qualifiers = qualifiers(&existing.annotations);
                existing.value = existing
                    .annotations
                    .iter()
                    .any(|annotation| annotation.ty == VALUE);
                continue;
            }
            injections.push(Injection {
                module: module.to_owned(),
                test,
                name: point.name,
                ty: point.ty,
                location: point.location,
                value: point
                    .annotations
                    .iter()
                    .any(|annotation| annotation.ty == VALUE),
                qualifiers: qualifiers(&point.annotations),
                annotations: point.annotations,
            });
        }

        Self {
            module: module.to_owned(),
            name,
            ty,
            location,
            aliases,
            supertypes,
            test,
            primary: has("org.springframework.context.annotation.Primary"),
            profiles: values(&annotations, |ty| ty == PROFILE, &["value"]),
            qualifiers: qualifiers(&annotations),
            factory,
            declared_by: None,
            configuration,
            auto_configuration,
            boot,
            conditional,
            injections,
            annotations,
        }
    }

    fn types(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.ty).chain(&self.supertypes)
    }

    fn property_prefix(&self) -> Option<String> {
        let annotation = self
            .annotations
            .iter()
            .find(|annotation| annotation.ty == PROPERTIES)?;
        let prefix = ["prefix", "value"]
            .into_iter()
            .find_map(|key| annotation.attributes.get(key)?.first());
        Some(prefix.map_or_else(String::new, |value| format!("{}.", value.name)))
    }
}

impl BeanIndex {
    pub fn build(
        snapshot: &JavaProjectSnapshot,
        responses: impl IntoIterator<Item = (String, Value)>,
    ) -> Result<Self> {
        let mut index = Self {
            revision: snapshot.revision,
            ..Self::default()
        };
        let mut projects = BTreeMap::<&str, Option<&JavaModule>>::new();
        for module in snapshot.modules() {
            if let Some(name) = module.name.as_deref() {
                projects
                    .entry(name)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(module));
            }
        }
        for (name, response) in responses {
            let module = projects
                .get(name.as_str())
                .copied()
                .flatten()
                .context("Unknown or ambiguous Spring project in Java snapshot")?;
            let resolved = dependencies(module, |owner, project| {
                let target = projects.get(project).copied().flatten()?;
                snapshot
                    .graph()
                    .dependencies(&owner.directory)?
                    .contains(&target.directory)
                    .then_some(target)
            });
            index.add_project(&snapshot.root, module, resolved, response)?;
        }
        index.index_types();
        Ok(index)
    }

    pub(super) fn add_project(
        &mut self,
        root: &Path,
        module: &JavaModule,
        resolved: BTreeMap<String, Visibility>,
        response: Value,
    ) -> Result<()> {
        let name = module.name.as_deref().context("Unnamed Spring project")?;
        let Value::Array(entries) = response else {
            anyhow::bail!("Expected a Spring Tools bean list");
        };
        ensure!(
            self.dependencies
                .insert(name.to_owned(), resolved)
                .is_none(),
            "Duplicate Spring project response"
        );
        let mut beans = BTreeMap::new();
        for entry in entries {
            let Ok(mut wire) = serde_json::from_value::<WireBean>(entry) else {
                self.omitted += 1;
                continue;
            };
            let path = &wire.symbol.location.path;
            let Some(source) = module
                .roots
                .iter()
                .filter(|source| path.starts_with(&source.path))
                .max_by_key(|source| source.path.components().count())
                .filter(|source| source.kind != JavaRootKind::Resource)
            else {
                self.omitted += 1;
                continue;
            };
            if !path.starts_with(root) || !wire.symbol.valid(path) {
                self.omitted += 1;
                continue;
            }
            // The response is flat, but a configuration also carries its factory beans among
            // unrelated children. Only this explicit ownership conveys class-level conditions.
            let children = std::mem::take(&mut wire.children);
            let parent = Bean::from_wire(name, source.test, wire, &mut self.omitted);
            let prefix = parent.property_prefix();
            for child in children {
                if child.get("isConfiguration").is_none() {
                    if let Some(prefix) = &prefix
                        && child.get("name").is_some()
                        && child.get("type").is_some()
                        && child.get("range").is_some()
                    {
                        match Property::from_child(child, &parent, prefix) {
                            Some(property) => self.properties.push(property),
                            None => self.omitted += 1,
                        }
                    }
                    continue;
                }
                let Ok(child) = serde_json::from_value::<WireBean>(child) else {
                    self.omitted += 1;
                    continue;
                };
                if !child.symbol.valid(&parent.location.path) {
                    self.omitted += 1;
                    continue;
                }
                let mut bean = Bean::from_wire(name, source.test, child, &mut self.omitted);
                if bean.factory {
                    bean.declared_by = Some(parent.location.clone());
                }
                bean.conditional |= parent.conditional;
                for profile in &parent.profiles {
                    if !bean.profiles.contains(profile) {
                        bean.profiles.push(profile.clone());
                    }
                }
                beans.insert(bean.key(), bean);
            }
            beans.entry(parent.key()).or_insert(parent);
        }
        // BeansIndexer emits one definition per alias. Source order gives the primary name,
        // and the common @Bean annotation distinguishes aliases from overloaded methods.
        let mut methods = BTreeSet::new();
        for bean in beans.into_values() {
            if !bean.aliases.is_empty()
                && let Some(method) = bean
                    .annotations
                    .iter()
                    .find(|annotation| annotation.ty == BEAN)
                    .and_then(|annotation| annotation.location.as_ref())
                && !methods.insert((method.path.clone(), method.range.start, method.range.end))
            {
                continue;
            }
            self.beans.push(bean);
        }
        Ok(())
    }

    pub(super) fn check_sources(
        &mut self,
        snapshot: &JavaProjectSnapshot,
        other_roots: &[PathBuf],
        visible: impl Fn(&Path) -> bool,
    ) -> Result<()> {
        let root = snapshot.root.canonicalize()?;
        let others = other_roots
            .iter()
            .map(|path| path.canonicalize())
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut checked = BTreeMap::<PathBuf, Option<String>>::new();
        let mut validate = |path: &Path, module: &str| {
            let owner = checked.entry(path.to_owned()).or_insert_with(|| {
                if !visible(path) {
                    return None;
                }
                let [owner] = snapshot.owners(path) else {
                    return None;
                };
                let owner = snapshot.module(&owner.module)?;
                let source = owner
                    .roots
                    .iter()
                    .filter(|source| {
                        source.kind != JavaRootKind::Resource && path.starts_with(&source.path)
                    })
                    .max_by_key(|source| source.path.components().count())?;
                let source_root = source.path.canonicalize().ok()?;
                let file = path.canonicalize().ok()?;
                (file.is_file()
                    && source_root.starts_with(&root)
                    && file.starts_with(&source_root)
                    && super::owned_path(&root, &others, &file)
                    && file.strip_prefix(&root).ok()?
                        == path.strip_prefix(snapshot.root.as_ref()).ok()?)
                .then(|| owner.name.clone())
                .flatten()
            });
            owner.as_deref() == Some(module)
        };
        let count = self.beans.len() + self.properties.len();
        self.beans
            .retain(|bean| validate(&bean.location.path, &bean.module));
        self.properties
            .retain(|property| validate(&property.location.path, &property.module));
        let removed = count - self.beans.len() - self.properties.len();
        if removed != 0 {
            self.omitted += removed;
            self.definitions.clear();
            self.references.clear();
            self.index_types();
        }
        Ok(())
    }

    pub(super) fn index_types(&mut self) {
        self.properties.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.module.cmp(&right.module))
                .then_with(|| left.location.path.cmp(&right.location.path))
                .then_with(|| left.location.range.start.cmp(&right.location.range.start))
        });
        self.properties.dedup();
        // A binding can be reported by Spring Tools even if the compiler
        // reader did not supply one. Keep both sources through policy rescans.
        self.configuration_sources = self
            .properties
            .iter()
            .map(|property| property.location.path.clone())
            .collect();
        for (index, bean) in self.beans.iter().enumerate() {
            if bean.has_configuration_bindings() {
                self.configuration_sources
                    .insert(bean.location.path.clone());
            }
            for ty in bean.types() {
                self.definitions.entry(ty.clone()).or_default().push(index);
            }
            for (number, point) in bean.injections.iter().enumerate() {
                if !point.value {
                    self.references
                        .entry(point.ty.clone())
                        .or_default()
                        .push((index, number));
                }
            }
        }
    }

    pub fn beans_at(&self, path: &Path, position: Position) -> Vec<&Bean> {
        self.beans
            .iter()
            .filter(|bean| bean.location.hit(&bean.annotations, path, position))
            .collect()
    }

    pub(super) fn has_configuration_source(&self, path: &Path) -> bool {
        self.configuration_sources.contains(path)
    }

    pub fn injections_at(&self, path: &Path, position: Position) -> Vec<(&Bean, &Injection)> {
        self.beans
            .iter()
            .flat_map(|bean| {
                bean.injections.iter().filter_map(move |point| {
                    point
                        .location
                        .hit(&point.annotations, path, position)
                        .then_some((bean, point))
                })
            })
            .collect()
    }

    pub fn properties_for(&self, module: &str) -> Vec<&Property> {
        self.properties_for_scope(module, false)
    }

    pub fn properties_for_scope(&self, module: &str, test: bool) -> Vec<&Property> {
        self.properties
            .iter()
            .filter(|property| self.visible(module, test, &property.module, property.test))
            .collect()
    }

    pub(super) fn visible(
        &self,
        module: &str,
        test: bool,
        target: &str,
        target_test: bool,
    ) -> bool {
        if module == target {
            return test || !target_test;
        }
        self.dependencies
            .get(module)
            .and_then(|dependencies| dependencies.get(target))
            .is_some_and(|access| {
                if target_test {
                    test && access.test_sources
                } else {
                    test || access.production
                }
            })
    }

    pub(super) fn definition_ids(&self, ty: &str) -> &[usize] {
        self.definitions
            .get(ty)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(super) fn eligible(&self, point: &Injection, bean: &Bean) -> bool {
        !point.value
            && self.visible(&point.module, point.test, &bean.module, bean.test)
            && point.qualifiers.iter().all(|qualifier| {
                qualifier == &bean.name
                    || bean.aliases.contains(qualifier)
                    || bean.qualifiers.contains(qualifier)
            })
    }

    /// Primary affects presentation only. Active profiles, conditions and runtime registrations
    /// are not established by the static index.
    pub fn candidates(&self, point: &Injection) -> Vec<&Bean> {
        let mut result: Vec<_> = self
            .definitions
            .get(&point.ty)
            .into_iter()
            .flatten()
            .filter_map(|&index| self.beans.get(index))
            .filter(|bean| self.eligible(point, bean))
            .collect();
        result.sort_by_key(|bean| (!bean.primary, &bean.module, &bean.name));
        result
    }

    pub fn usages(&self, bean: &Bean) -> Vec<(&Bean, &Injection)> {
        bean.types()
            .flat_map(|ty| self.references.get(ty).into_iter().flatten())
            .filter_map(|&(index, number)| {
                let owner = self.beans.get(index)?;
                let point = owner.injections.get(number)?;
                self.eligible(point, bean).then_some((owner, point))
            })
            .collect()
    }
}

impl Bean {
    fn key(&self) -> (PathBuf, Position, Position, String, String) {
        let range = self.location.range;
        (
            self.location.path.clone(),
            range.start,
            range.end,
            self.name.clone(),
            self.ty.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_project::{JavaModuleReference, JavaOrigin, JavaProjectKind, JavaSourceRoot};
    use serde_json::json;

    const QUALIFIER: &str = "org.springframework.beans.factory.annotation.Qualifier";
    const APP: &str = "app/src/Demo.java";
    const LIB: &str = "lib/src/Routes.java";

    fn root() -> PathBuf {
        std::env::temp_dir().join("spring project")
    }

    fn module(name: &str, references: &[&str]) -> JavaModule {
        let directory = root().join(name);
        let roots = [("src", false), ("test", true)].map(|(path, test)| JavaSourceRoot {
            path: directory.join(path),
            kind: JavaRootKind::Source,
            kind_origin: JavaOrigin::Jdt,
            test,
            source_set: None,
            generated: None,
            output: None,
        });
        JavaModule {
            name: Some(name.to_owned()),
            directory,
            kind: JavaProjectKind::Maven,
            roots: roots.into(),
            output: None,
            dependencies: references
                .iter()
                .map(|name| JavaModuleReference {
                    project: (*name).to_owned(),
                    scope: None,
                    test: false,
                    without_test_code: true,
                })
                .collect(),
            libraries: Vec::new(),
            compiler: Default::default(),
            unresolved_entries: 0,
        }
    }

    fn location(file: &str, line: u32) -> Value {
        let uri = lsp::Uri::from_file_path(root().join(file)).expect("file URI");
        json!({"uri":uri, "range":{"start":{"line":line,"character":8},"end":{"line":line,"character":13}}})
    }

    fn candidates<'a>(index: &'a BeanIndex, file: &str, line: u32) -> Vec<&'a str> {
        let hits = index.injections_at(&root().join(file), Position::new(line, 9));
        let [(_, point)] = hits.as_slice() else {
            panic!("expected a unique injection point")
        };
        index
            .candidates(point)
            .into_iter()
            .map(|bean| bean.name.as_str())
            .collect()
    }

    #[test]
    fn qualified_constructor_and_value_keep_distinct_semantics() -> Result<()> {
        fn assert_background_safe<T: Send + Sync>() {}
        assert_background_safe::<BeanIndex>();
        let mut index = BeanIndex::default();
        let lib = module("lib", &[]);
        let application = module("app", &["lib", "other"]);
        let app = json!({
            "name":"demo", "type":"app.Demo", "location":location(APP, 10),
            "isConfiguration":true, "isInterface":false,
            "annotations":[
                {"annotationType":"app.Entry","location":location(APP, 8)},
                {"annotationType":"org.springframework.boot.autoconfigure.SpringBootApplication","isMetaAnnotation":true}
            ],
            "injectionPoints":[
                {"name":"route","type":"api.Route","location":location(APP, 14)},
                {"name":"selected","type":"api.Route","location":location(APP, 16)},
                {"name":"selected","type":"api.Route","location":location(APP, 16),"annotations":[
                    {"annotationType":"org.springframework.beans.factory.annotation.Autowired"},
                    {"annotationType":QUALIFIER,"location":location(APP, 15),"attributes":{"value":[{"name":"beta"}]}}
                ]},
                {"name":"message","type":"java.lang.String","location":location(APP, 20),"annotations":[
                    {"annotationType":VALUE,"attributes":{"value":[{"name":"${service.message}"}]}}
                ]}
            ]
        });
        index.add_project(
            &root(),
            &application,
            dependencies(&application, |_, name| (name == "lib").then_some(&lib)),
            json!([app]),
        )?;
        index.add_project(&root(), &module("lib", &[]), BTreeMap::new(), json!([
            {"name":"primary","type":"lib.Alpha","location":location(LIB, 77),"supertypes":["api.Route"],
             "annotations":[{"annotationType":"lib.RouteAdapter"},
                {"annotationType":"org.springframework.stereotype.Component","isMetaAnnotation":true},
                {"annotationType":"org.springframework.context.annotation.Primary"}]},
            {"name":"beta","type":"lib.Beta","location":location(LIB, 88),"supertypes":["api.Route"],
             "annotations":[{"annotationType":PROFILE,"attributes":{"value":[{"name":"dev"}]}},
                {"annotationType":"org.springframework.boot.autoconfigure.condition.ConditionalOnProperty"}]},
            {"name":"sameSimpleName","type":"another.Route","location":location(LIB, 94)},
            {"name":"text","type":"java.lang.String","location":location(LIB, 96)}
        ]))?;
        index.add_project(
            &root(),
            &module("other", &[]),
            BTreeMap::new(),
            json!([
                {"name":"other","type":"api.Route","location":location("other/src/Route.java", 9)}
            ]),
        )?;
        index.index_types();
        assert_eq!(index.omitted, 0);
        assert!(index.has_configuration_source(&root().join(APP)));
        assert!(!index.has_configuration_source(&root().join(LIB)));
        let demo = index
            .beans_at(&root().join(APP), Position::new(8, 9))
            .pop()
            .expect("composed boot annotation");
        assert!(demo.boot && demo.configuration);
        assert_eq!(demo.injections.len(), 3);
        assert_eq!(candidates(&index, APP, 14), ["primary", "beta"]);
        assert_eq!(candidates(&index, APP, 15), ["beta"]);
        assert_eq!(candidates(&index, APP, 16), ["beta"]);
        assert!(candidates(&index, APP, 20).is_empty());
        let value = demo
            .injections
            .iter()
            .find(|point| point.value)
            .expect("value");
        assert_eq!(
            values(&value.annotations, |ty| ty == VALUE, &["value"]),
            ["${service.message}"]
        );
        let usages = |name| {
            index.usages(
                index
                    .beans
                    .iter()
                    .find(|bean| bean.name == name)
                    .expect("bean"),
            )
        };
        assert_eq!(usages("primary").len(), 1);
        assert_eq!(usages("beta").len(), 2);
        assert!(usages("other").is_empty() && usages("text").is_empty());
        let beta = index
            .beans
            .iter()
            .find(|bean| bean.name == "beta")
            .expect("beta");
        assert!(beta.conditional);
        assert_eq!(beta.profiles, ["dev"]);
        Ok(())
    }

    #[test]
    fn factory_aliases_and_flattened_children_share_one_definition() -> Result<()> {
        let mut index = BeanIndex::default();
        let factory = json!({
            "name":"route","type":"api.Route","location":location(APP, 45),
            "isConfiguration":false,"isInterface":true,
            "annotations":[{"annotationType":BEAN,"location":location(APP, 44),
                "attributes":{"name":[{"name":"route"},{"name":"alias"}]}}],
            "injectionPoints":[{"name":"adapter","type":"api.Adapter","location":location(APP, 46),
                "annotations":[{"annotationType":QUALIFIER,"attributes":{"value":[{"name":"external"}]}}]}]
        });
        let mut alias = factory.clone();
        alias["name"] = json!("alias");
        alias["location"] = location(APP, 47);
        let configuration = json!({
            "name":"configuration","type":"app.Settings","location":location(APP, 25),
            "isConfiguration":true, "annotations":[
                {"annotationType":PROFILE,"attributes":{"value":[{"name":"!prod"}]}},
                {"annotationType":"org.springframework.boot.autoconfigure.AutoConfiguration"}
            ],
            "children":[alias, factory, {"name":"service.message","type":"java.lang.String"}],
            "injectionPoints":[{"name":"route","type":"api.Route","location":location(APP, 28),
                "annotations":[{"annotationType":QUALIFIER,"attributes":{"value":[{"name":"alias"}]}}]}]
        });
        index.add_project(&root(), &module("app", &[]), BTreeMap::new(), json!([
            alias, configuration, factory,
            {"name":"adapter","type":"api.Adapter","location":location(APP, 55),
             "annotations":[{"annotationType":QUALIFIER,"attributes":{"value":[{"name":"external"}]}}]}
        ]))?;
        index.index_types();
        assert_eq!(index.omitted, 0);
        assert_eq!(index.beans.len(), 3);
        let route = index
            .beans_at(&root().join(APP), Position::new(44, 9))
            .pop()
            .expect("bean method");
        assert!(route.factory && route.conditional && !route.boot);
        assert_eq!(route.profiles, ["!prod"]);
        assert_eq!(route.aliases, ["alias"]);
        assert_eq!(index.usages(route).len(), 1);
        assert_eq!(candidates(&index, APP, 28), ["route"]);
        assert_eq!(candidates(&index, APP, 46), ["adapter"]);
        Ok(())
    }

    #[test]
    fn test_only_dependencies_do_not_leak_into_main_sources() -> Result<()> {
        let mut index = BeanIndex::default();
        let lib = module("lib", &[]);
        let mut app = module("app", &["lib"]);
        app.dependencies.first_mut().expect("reference").test = true;
        let consumer = |file| {
            json!({"name":"consumer","type":"app.Consumer","location":location(file, 1),
            "injectionPoints":[{"name":"route","type":"api.Route","location":location(file, 3)}]})
        };
        let test = "app/test/Routes.java";
        index.add_project(&root(), &app, dependencies(&app, |_, name| (name == "lib").then_some(&lib)), json!([
            consumer(APP), consumer(test), {"name":"mock","type":"api.Route","location":location(test, 6)}
        ]))?;
        index.add_project(
            &root(),
            &module("lib", &[]),
            BTreeMap::new(),
            json!([
                {"name":"external","type":"api.Route","location":location(LIB, 10)},
                {"name":"private","type":"api.Route","location":location("lib/test/Route.java", 10)}
            ]),
        )?;
        index.index_types();
        assert!(candidates(&index, APP, 3).is_empty());
        assert_eq!(candidates(&index, test, 3), ["mock", "external"]);
        Ok(())
    }

    #[test]
    fn configuration_properties_only_use_field_ranges_in_visible_modules() -> Result<()> {
        let app = module("app", &["bridge"]);
        let bridge = module("bridge", &["lib"]);
        let lib = module("lib", &["app"]);
        let resolved = dependencies(&app, |_, name| match name {
            "bridge" => Some(&bridge),
            "lib" => Some(&lib),
            "app" => Some(&app),
            _ => None,
        });
        let mut index = BeanIndex::default();
        index.add_project(&root(), &app, resolved, json!([]))?;
        let field = json!({
            "name":"service.message","type":"java.lang.String","range":location(LIB, 7)["range"],
            "contentHash":"39a818b6da20","children":[]
        });
        let mut invalid = field.clone();
        invalid["range"]["end"]["line"] = json!(0);
        let settings = json!({
            "name":"serviceProperties","type":"lib.ServiceProperties","location":location(LIB, 5),
            "annotations":[{"annotationType":PROPERTIES,"attributes":{"value":[{"name":"service"}]}}],
            "children":[field, invalid,
                {"path":"/service","methodSignature":"lib.Service.home()","range":location(LIB, 11)["range"]},
                {"name":"service.factory","type":"lib.Factory","isConfiguration":false,"location":location(LIB, 12)}
            ]
        });
        let mut test = settings.clone();
        test["location"] = location("lib/test/Settings.java", 2);
        test["children"] = json!([field]);
        let mut unrelated = settings.clone();
        unrelated["annotations"] = json!([{"annotationType":"other.ConfigurationProperties"}]);
        unrelated["children"] = json!([field]);
        unrelated["location"] = location(LIB, 23);
        index.add_project(
            &root(),
            &lib,
            BTreeMap::new(),
            json!([settings, test, unrelated]),
        )?;
        index.index_types();
        let properties = index.properties_for("app");
        assert!(index.has_configuration_source(&root().join(LIB)));
        let [property] = properties.as_slice() else {
            panic!("expected one property")
        };
        assert_eq!(property.name, "service.message");
        assert_eq!(property.ty, "java.lang.String");
        assert_eq!(property.module, "lib");
        assert_eq!(property.location.path, root().join(LIB));
        assert_eq!(property.location.range.start, Position::new(7, 8));
        assert_eq!(index.properties_for_scope("app", true).len(), 1);
        assert_eq!(index.properties_for_scope("lib", true).len(), 2);
        assert!(index.properties_for("other").is_empty());
        assert_eq!(index.omitted, 1);
        Ok(())
    }

    #[test]
    fn malformed_and_external_sources_are_never_navigation_targets() -> Result<()> {
        let mut index = BeanIndex::default();
        let module = module("app", &[]);
        assert!(
            index
                .add_project(&root(), &module, BTreeMap::new(), Value::Null)
                .is_err()
        );
        let mut invalid = location(APP, 7);
        invalid["range"]["end"]["character"] = json!(7);
        let mut overflow = location(APP, 7);
        overflow["range"]["end"]["line"] = json!(u32::MAX);
        let mut network = location(APP, 1);
        network["uri"] = json!("file://host/Source.java");
        let mut traversal = location(APP, 1);
        traversal["uri"] = json!(
            traversal["uri"]
                .as_str()
                .expect("URI")
                .replace("Demo.java", "%2e%2e/Demo.java")
        );
        let symbol =
            |location: Value| json!({"name":"target","type":"app.Demo","location":location});
        index.add_project(&root(), &module, BTreeMap::new(), json!([
            symbol(invalid), symbol(overflow), symbol(network), symbol(traversal), symbol(location(LIB, 9)),
            {"name":"source","type":"app.Source","location":location(APP, 1),
                "injectionPoints":[symbol(location(LIB, 5)),symbol(location(APP, 8))]}
        ]))?;
        assert_eq!(index.beans.len(), 1);
        assert_eq!(index.omitted, 6);
        assert_eq!(
            index
                .injections_at(&root().join(APP), Position::new(8, 8))
                .len(),
            1
        );
        assert!(
            index
                .injections_at(&root().join(APP), Position::new(8, 13))
                .is_empty()
        );
        assert!(
            index
                .beans_at(&root().join(LIB), Position::new(9, 8))
                .is_empty()
        );
        Ok(())
    }
}
