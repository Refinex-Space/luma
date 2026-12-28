use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use platform::{Condition, Platform};
use semver::{Version, VersionReq};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use toml::Value;

#[path = "cargo/platform.rs"]
mod platform;

type Manifests = BTreeMap<String, Arc<Value>>;

const MAX_FEATURES: usize = 1024;
const MAX_FEATURE_EDGES: usize = 4096;

#[derive(Clone, Copy)]
struct Manifest<'a> {
    directory: &'a Path,
    value: &'a Value,
}

struct Package<'a> {
    manifest: Manifest<'a>,
    workspace: Option<Manifest<'a>>,
    name: &'a str,
    source: &'a Path,
}

#[derive(PartialEq)]
enum Target {
    Library,
    Binary,
    Test,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Context {
    platform: Option<Platform>,
    features: Option<Features>,
    no_default_features: Option<bool>,
}

#[derive(Clone, PartialEq, Eq)]
enum Features {
    All,
    Selected(BTreeSet<(Option<String>, String)>),
}

impl Context {
    pub(super) fn from_options(options: Option<&serde_json::Value>) -> Self {
        options.and_then(Self::parse).unwrap_or_default()
    }

    fn parse(options: &serde_json::Value) -> Option<Self> {
        let options = options.as_object()?;
        if options
            .keys()
            .any(|key| key.starts_with("cargo.") || key.starts_with("rust-analyzer"))
            || options
                .get("linkedProjects")
                .is_some_and(|projects| projects.as_array().is_none_or(|list| !list.is_empty()))
        {
            return None;
        }
        let cargo = options.get("cargo")?.as_object()?;
        // Extra command arguments, environment and custom cfgs can override
        // the structured fields. Do not retain them or try to interpret them.
        for (key, value) in cargo {
            match key.as_str() {
                "target" | "features" | "noDefaultFeatures" | "sysroot" | "sysrootSrc"
                | "targetDir" | "allTargets" | "autoreload" | "noDeps" => {}
                "buildScripts"
                    if value
                        .as_object()?
                        .get("overrideCommand")
                        .is_none_or(serde_json::Value::is_null) => {}
                "configPath" if value.is_null() => {}
                "extraArgs" | "metadataExtraArgs" | "cfgs" if value.as_array()?.is_empty() => {}
                "extraEnv" if value.as_object()?.is_empty() => {}
                _ => return None,
            }
        }
        let platform = match cargo.get("target") {
            None | Some(serde_json::Value::Null) => None,
            Some(target) => Some(Platform::parse(target.as_str()?)?),
        };
        let no_default_features = match cargo.get("noDefaultFeatures") {
            Some(value) => Some(value.as_bool()?),
            None => None,
        };
        let features = match cargo.get("features") {
            None => None,
            Some(value) if value.as_str() == Some("all") => Some(Features::All),
            Some(value) => {
                let names = value.as_array()?;
                if names.len() > MAX_FEATURES {
                    return None;
                }
                let mut selected = BTreeSet::new();
                for name in names {
                    let name = name.as_str()?;
                    let (package, name) = match name.split_once('/') {
                        Some((package, name)) => (Some(feature_name(package)?.to_owned()), name),
                        None => (None, name),
                    };
                    selected.insert((package, feature_name(name)?.to_owned()));
                }
                if no_default_features == Some(false) {
                    selected.insert((None, "default".to_owned()));
                }
                Some(Features::Selected(selected))
            }
        };
        Some(Self {
            platform,
            features,
            no_default_features,
        })
    }
}

fn feature_name(name: &str) -> Option<&str> {
    (name.len() <= 256
        && name.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '.')))
    .then_some(name)
}

impl Features {
    fn enabled_dependencies<'a>(
        &'a self,
        caller: &'a Package<'_>,
        dependencies: &[Dependency<'a>],
    ) -> Option<BTreeSet<&'a str>> {
        let definitions = match caller.manifest.value.get("features") {
            Some(table) => Some(table.as_table()?),
            None => None,
        };
        if definitions.is_some_and(|table| table.len() > MAX_FEATURES) {
            return None;
        }
        // A dep: reference anywhere in the table suppresses the implicit
        // feature, even when that particular reference is unreachable.
        let mut hidden = BTreeSet::new();
        let mut remaining = MAX_FEATURE_EDGES;
        for (name, edges) in definitions.into_iter().flatten() {
            feature_name(name)?;
            let edges = edges.as_array()?;
            remaining = remaining.checked_sub(edges.len())?;
            for edge in edges {
                if let Some(key) = edge.as_str()?.strip_prefix("dep:") {
                    hidden.insert(feature_name(key)?);
                }
            }
        }
        let mut pending: Vec<_> = match self {
            Self::All => definitions
                .into_iter()
                .flat_map(|table| table.keys())
                .map(String::as_str)
                .chain(
                    dependencies
                        .iter()
                        .filter(|dep| dep.optional)
                        .map(|dep| dep.key),
                )
                .collect(),
            Self::Selected(selected) => selected
                .iter()
                .filter(|(package, _)| {
                    package
                        .as_deref()
                        .is_none_or(|package| package == caller.name)
                })
                .map(|(_, name)| name.as_str())
                .collect(),
        };
        let mut visited = BTreeSet::new();
        let mut enabled = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if !visited.insert(name) {
                continue;
            }
            let Some(edges) = definitions.and_then(|table| table.get(name)) else {
                if !hidden.contains(name) {
                    enabled.insert(name);
                }
                continue;
            };
            for edge in edges.as_array()? {
                let edge = edge.as_str()?;
                if let Some(key) = edge.strip_prefix("dep:") {
                    enabled.insert(key);
                } else if let Some((key, feature)) = edge.split_once('/') {
                    feature_name(feature)?;
                    if let Some(key) = key.strip_suffix('?') {
                        // A weak forward cannot activate an optional dependency.
                        feature_name(key)?;
                    } else {
                        enabled.insert(feature_name(key)?);
                    }
                } else {
                    pending.push(feature_name(edge)?);
                }
            }
        }
        Some(enabled)
    }
}

struct Dependency<'a> {
    key: &'a str,
    value: &'a Value,
    condition: Condition,
    optional: bool,
}

#[cfg(test)]
pub(super) fn imports(manifests: &Manifests, caller: &str, callee: &str) -> Option<Vec<String>> {
    imports_with(manifests, caller, callee, &Context::default())
}

pub(super) fn imports_with(
    manifests: &Manifests,
    caller: &str,
    callee: &str,
    context: &Context,
) -> Option<Vec<String>> {
    let caller = Path::new(caller);
    let callee = Path::new(callee);
    if [caller, callee].iter().any(|path| {
        path.extension().is_none_or(|extension| extension != "rs") || path.ends_with("build.rs")
    }) {
        return None;
    }
    if caller.parent() == callee.parent() && ancestors(manifests, caller).next().is_none() {
        return Some(Vec::new());
    }
    let caller = Package::owner(manifests, caller)?;
    let callee = Package::owner(manifests, callee)?;
    let from = caller.target()?;
    let to = callee.target()?;
    if to == Target::Test {
        return None;
    }
    if caller.manifest.directory == callee.manifest.directory {
        return Some(Vec::new());
    }
    let workspace = caller.workspace?;
    if workspace.directory != callee.workspace?.directory
        || caller.name == callee.name
        || to != Target::Library
    {
        return None;
    }
    let dependencies = caller.dependencies(from, context.platform.as_ref())?;
    let enabled = context
        .features
        .as_ref()
        .and_then(|features| features.enabled_dependencies(&caller, &dependencies));
    let mut names = Vec::new();
    let mut aliases = BTreeMap::new();
    let mut uncertain = Vec::new();
    for Dependency {
        key,
        value,
        mut condition,
        optional,
    } in dependencies
    {
        if optional {
            match &enabled {
                Some(keys) if keys.contains(key) => {}
                Some(_) if context.no_default_features.is_some() => continue,
                _ => condition = Condition::Unknown,
            }
        }
        let name = caller.import_name(key, value, &callee, workspace);
        let binding = (key, name.is_some());
        for alias in std::iter::once(key.replace('-', "_")).chain(name.iter().cloned()) {
            if condition == Condition::Unknown {
                uncertain.push((alias, binding));
            } else if aliases
                .insert(alias, binding)
                .is_some_and(|other| other != binding)
            {
                return None;
            }
        }
        if condition == Condition::Enabled {
            names.extend(name);
        }
    }
    // An unresolved section can invalidate an otherwise proven import,
    // including when the same key might point at a different package. Other
    // unknown names need not block unrelated unconditional imports.
    for (alias, binding) in uncertain {
        if let Some(confirmed) = aliases.get(&alias)
            && confirmed.1
            && *confirmed != binding
        {
            return None;
        }
    }
    names.sort_unstable();
    names.dedup();
    (!names.is_empty()).then_some(names)
}

fn ancestors<'a>(manifests: &'a Manifests, path: &'a Path) -> impl Iterator<Item = Manifest<'a>> {
    manifests.iter().filter_map(move |(name, value)| {
        let directory = Path::new(name).parent()?;
        path.starts_with(directory)
            .then_some(Manifest { directory, value })
    })
}

impl<'a> Package<'a> {
    fn owner(manifests: &'a Manifests, path: &'a Path) -> Option<Self> {
        let manifest =
            ancestors(manifests, path).max_by_key(|item| item.directory.as_os_str().len())?;
        let package = manifest.value.get("package")?;
        let name = package.get("name")?.as_str()?;
        if name.is_empty() {
            return None;
        }
        let workspace = ancestors(manifests, path)
            .filter_map(|item| {
                Some(Manifest {
                    directory: item.directory,
                    value: item.value.get("workspace")?,
                })
            })
            .max_by_key(|item| item.directory.as_os_str().len());
        if let Some(explicit) = package.get("workspace") {
            let root = workspace?.directory;
            if root == manifest.directory
                || local_path(manifest.directory, explicit.as_str()?, root)? != root
            {
                return None;
            }
        }
        if let Some(workspace) = workspace {
            workspace.value.as_table()?;
            let member = manifest.directory.strip_prefix(workspace.directory).ok()?;
            if !member.as_os_str().is_empty() {
                let members = patterns(workspace.value.get("members")?)?;
                if !members.is_match(member) {
                    return None;
                }
                if let Some(exclude) = workspace.value.get("exclude") {
                    let excluded = patterns(exclude)?;
                    if member.ancestors().any(|parent| excluded.is_match(parent)) {
                        return None;
                    }
                }
            }
        }
        Some(Self {
            manifest,
            workspace,
            name,
            source: path.strip_prefix(manifest.directory).ok()?,
        })
    }

    fn target(&self) -> Option<Target> {
        let manifest = self.manifest.value;
        let package = manifest.get("package")?;
        let source = self.source;
        if let Some(build) = package.get("build")
            && !build.is_bool()
            && target_path(build)? == source
        {
            return None;
        }
        let binary = source == Path::new("src/main.rs") || source.starts_with("src/bin");
        let test = source.strip_prefix("tests").ok();
        let library = manifest.get("lib");
        let entry = match library.and_then(|library| library.get("path")) {
            Some(path) => target_path(path)?,
            None => PathBuf::from("src/lib.rs"),
        };
        // An explicit library entry under tests/ cannot establish that
        // the reference is compiled with dev-dependencies in scope.
        if source == entry && (test.is_some() || binary) {
            return None;
        }
        let mut declared = None;
        for section in ["test", "bin", "example", "bench"] {
            let Some(targets) = manifest.get(section) else {
                continue;
            };
            for target in targets.as_array()? {
                let matches = match target.get("path") {
                    Some(path) => target_path(path)? == source,
                    None if section == "test" && test.is_some() || section == "bin" && binary => {
                        let name = target.get("name")?.as_str()?;
                        if source == Path::new("src/main.rs") {
                            self.name == name
                        } else if source.ends_with("main.rs") {
                            source.parent()?.file_name()? == name
                        } else {
                            source.file_stem()? == name
                        }
                    }
                    None => false,
                };
                if matches {
                    if declared.is_some()
                        || source == entry
                        || target.get("required-features").is_some()
                    {
                        return None;
                    }
                    declared = Some(match section {
                        "test" if !binary => Target::Test,
                        "bin" if test.is_none() => Target::Binary,
                        _ => return None,
                    });
                }
            }
        }
        if declared.is_some() {
            return declared;
        }
        // A module called tests.rs under src/ does not establish cfg(test).
        if let Some(test) = test {
            let entry = test.components().count() == 1
                || test.components().count() == 2 && test.ends_with("main.rs");
            return (entry && flag(package, "autotests", true)?).then_some(Target::Test);
        }
        if binary {
            return flag(package, "autobins", true)?.then_some(Target::Binary);
        }
        if source.ends_with("tests.rs") || source.iter().any(|part| part == "tests") {
            return None;
        }
        if let Some(library) = library {
            library.as_table()?;
            if flag(library, "proc-macro", false)?
                || library.get("name").is_some_and(|name| {
                    name.as_str()
                        .is_none_or(|name| name.is_empty() || name.contains('-'))
                })
            {
                return None;
            }
            if let Some(types) = library.get("crate-type")
                && !types
                    .as_array()?
                    .iter()
                    .any(|kind| matches!(kind.as_str(), Some("lib" | "rlib" | "dylib")))
            {
                return None;
            }
        } else if !flag(package, "autolib", true)? {
            return None;
        }
        let parent = entry.parent()?;
        (source == entry
            || !parent.as_os_str().is_empty()
                && source.starts_with(parent)
                && source != Path::new("src/lib.rs"))
        .then_some(Target::Library)
    }

    fn dependencies(
        &self,
        from: Target,
        platform: Option<&Platform>,
    ) -> Option<Vec<Dependency<'a>>> {
        let mut result = Vec::new();
        let mut collect = |scope: &'a Value, condition: Condition| -> Option<()> {
            for section in ["dependencies", "dev-dependencies"] {
                if section == "dev-dependencies" && from != Target::Test {
                    continue;
                }
                let Some(dependencies) = scope.get(section) else {
                    continue;
                };
                for (key, value) in dependencies.as_table()? {
                    let optional = flag(value, "optional", false)?;
                    if optional && section == "dev-dependencies" {
                        return None;
                    }
                    result.push(Dependency {
                        key,
                        value,
                        condition,
                        optional,
                    });
                }
            }
            Some(())
        };
        collect(self.manifest.value, Condition::Enabled)?;
        if let Some(targets) = self.manifest.value.get("target") {
            for (selector, scope) in targets.as_table()? {
                let condition =
                    platform.map_or(Condition::Unknown, |platform| platform.matches(selector));
                if condition != Condition::Disabled {
                    collect(scope, condition)?;
                }
            }
        }
        Some(result)
    }

    fn import_name(
        &self,
        key: &str,
        dependency: &Value,
        callee: &Self,
        workspace: Manifest<'_>,
    ) -> Option<String> {
        let inherited = dependency.get("workspace").is_some();
        let (base, dependency) = if inherited {
            if !flag(dependency, "workspace", false)?
                || dependency.as_table()?.keys().any(|field| {
                    !matches!(
                        field.as_str(),
                        "workspace" | "default-features" | "features" | "optional" | "public"
                    )
                })
            {
                return None;
            }
            (
                workspace.directory,
                workspace.value.get("dependencies")?.get(key)?,
            )
        } else {
            (self.manifest.directory, dependency)
        };
        if inherited && flag(dependency, "optional", false)?
            || dependency.as_table()?.keys().any(|field| {
                !matches!(
                    field.as_str(),
                    "path"
                        | "package"
                        | "version"
                        | "default-features"
                        | "features"
                        | "optional"
                        | "public"
                )
            })
            || local_path(base, dependency.get("path")?.as_str()?, workspace.directory)?
                != callee.manifest.directory
        {
            return None;
        }
        if let Some(requirement) = dependency.get("version") {
            let version = callee.manifest.value.get("package")?.get("version")?;
            let version = if flag(version, "workspace", false)? {
                workspace.value.get("package")?.get("version")?
            } else {
                version
            };
            if !VersionReq::parse(requirement.as_str()?)
                .ok()?
                .matches(&Version::parse(version.as_str()?).ok()?)
            {
                return None;
            }
        }
        let name = if let Some(package) = dependency.get("package") {
            (package.as_str()? == callee.name).then_some(key)?
        } else {
            if key != callee.name {
                return None;
            }
            match callee
                .manifest
                .value
                .get("lib")
                .and_then(|lib| lib.get("name"))
            {
                Some(name) => name.as_str()?,
                None => key,
            }
        };
        (!name.is_empty()).then(|| name.replace('-', "_"))
    }
}

fn flag(value: &Value, field: &str, default: bool) -> Option<bool> {
    value.get(field).map_or(Some(default), Value::as_bool)
}

fn patterns(values: &Value) -> Option<GlobSet> {
    let mut patterns = GlobSetBuilder::new();
    for value in values.as_array()? {
        let pattern = value
            .as_str()?
            .trim_start_matches("./")
            .trim_end_matches('/');
        if pattern.is_empty() || pattern.contains(['{', '}', '\\', ':']) || pattern.starts_with('/')
        {
            return None;
        }
        patterns.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .ok()?,
        );
    }
    patterns.build().ok()
}

fn target_path(path: &Value) -> Option<PathBuf> {
    local_path(Path::new(""), path.as_str()?, Path::new(""))
}

fn local_path(base: &Path, path: &str, boundary: &Path) -> Option<PathBuf> {
    if path.is_empty() || path.contains(['\\', ':', '\0']) {
        return None;
    }
    let mut result = base.to_path_buf();
    let mut descended = false;
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            // Only the caller's ancestors and the target's ancestors were
            // checked for symlinks. Never cancel an unseen directory with "..".
            Component::ParentDir if !descended && result != boundary && result.pop() => {}
            Component::Normal(name) => {
                descended = true;
                result.push(name);
            }
            _ => return None,
        }
    }
    Some(result)
}

#[cfg(test)]
mod cargo_workspace {
    use super::*;

    const CALLER: &str = "crates/app/src/main.rs";
    const CALLEE: &str = "crates/my-core/src/lib.rs";

    fn manifest(text: &str) -> Arc<Value> {
        Arc::new(toml::from_str(text).expect("fixture manifest"))
    }

    fn workspace(dependencies: &str) -> Manifests {
        BTreeMap::from([
            (
                "Cargo.toml".into(),
                manifest("[workspace]\nmembers = ['crates/*']"),
            ),
            (
                "crates/app/Cargo.toml".into(),
                manifest(&format!("[package]\nname = 'app'\n{dependencies}")),
            ),
            (
                "crates/my-core/Cargo.toml".into(),
                manifest("[package]\nname = 'my-core'\nversion = '1.2.3'"),
            ),
        ])
    }

    #[test]
    fn path_direction_package_identity_and_library_name() {
        let mut manifests = workspace("[dependencies]\nmy-core = { path = '../my-core' }");
        assert_eq!(
            imports(&manifests, CALLER, CALLEE),
            Some(vec!["my_core".into()])
        );
        assert_eq!(imports(&manifests, CALLEE, CALLER), None);
        manifests.insert(
            "crates/my-core/Cargo.toml".into(),
            manifest("[package]\nname = 'my-core'\n[lib]\nname = 'engine'\npath = 'src/engine.rs'"),
        );
        let target = "crates/my-core/src/engine.rs";
        assert_eq!(
            imports(&manifests, CALLER, target),
            Some(vec!["engine".into()])
        );
        manifests.insert("crates/app/Cargo.toml".into(), manifest(
            "[package]\nname = 'app'\n[dependencies]\nrenamed-core = { package = 'my-core', path = '../my-core' }"
        ));
        assert_eq!(
            imports(&manifests, CALLER, target),
            Some(vec!["renamed_core".into()])
        );
    }

    #[test]
    fn inheritance_is_relative_to_the_nearest_workspace() {
        let mut manifests = BTreeMap::from([
            (
                "Cargo.toml".into(),
                manifest("[workspace]\nmembers = ['other']"),
            ),
            (
                "build/dist-tools/Cargo.toml".into(),
                manifest(
                    "[workspace]\nmembers = ['bins/*', 'crates/*']\n[workspace.dependencies]\nappinfo = { path = 'crates/appinfo' }",
                ),
            ),
            (
                "build/dist-tools/bins/product-files/Cargo.toml".into(),
                manifest(
                    "[package]\nname = 'product-files'\nworkspace = '../..'\n[dependencies]\nappinfo.workspace = true",
                ),
            ),
            (
                "build/dist-tools/crates/appinfo/Cargo.toml".into(),
                manifest("[package]\nname = 'appinfo'"),
            ),
        ]);
        let caller = "build/dist-tools/bins/product-files/src/mac.rs";
        let callee = "build/dist-tools/crates/appinfo/src/facts.rs";
        assert_eq!(
            imports(&manifests, caller, callee),
            Some(vec!["appinfo".into()])
        );
        manifests.insert("build/dist-tools/Cargo.toml".into(), manifest(
            "[workspace]\nmembers = ['bins/*', 'crates/*']\n[workspace.dependencies]\nappinfo = { path = '../../crates/appinfo' }"
        ));
        assert_eq!(imports(&manifests, caller, callee), None);
    }

    #[test]
    fn direct_edges_only() {
        let mut manifests = workspace("[dependencies]\nmid = { path = '../mid' }");
        manifests.insert(
            "crates/mid/Cargo.toml".into(),
            manifest("[package]\nname = 'mid'\n[dependencies]\nmy-core = { path = '../my-core' }"),
        );
        let middle = "crates/mid/src/lib.rs";
        assert_eq!(
            imports(&manifests, CALLER, middle),
            Some(vec!["mid".into()])
        );
        assert_eq!(
            imports(&manifests, middle, CALLEE),
            Some(vec!["my_core".into()])
        );
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
        assert_eq!(imports(&manifests, CALLEE, middle), None);
    }

    #[test]
    fn membership_and_exclusions_are_checked_on_both_sides() {
        for declaration in [
            "members = ['crates/app']",
            "members = ['crates/my-core']",
            "members = ['*']",
            "members = ['crates/*']\nexclude = ['crates/my-*']",
            "members = ['crates/*']\nexclude = ['crates/app']",
            "members = ['crates/*']\nexclude = [42]",
        ] {
            let mut manifests = workspace("[dependencies]\nmy-core = { path = '../my-core' }");
            manifests.insert(
                "Cargo.toml".into(),
                manifest(&format!("[workspace]\n{declaration}")),
            );
            assert_eq!(imports(&manifests, CALLER, CALLEE), None, "{declaration}");
        }
        let mut manifests = workspace("[dependencies]\nmy-core = { path = '../my-core' }");
        manifests.remove("Cargo.toml");
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
        manifests.insert("Cargo.toml".into(), manifest(
            "[workspace]\nmembers = ['crates/*']\n[package]\nname = 'root'\n[dependencies]\nmy-core = { path = './crates/my-core' }"
        ));
        assert_eq!(
            imports(&manifests, "src/main.rs", CALLEE),
            Some(vec!["my_core".into()])
        );
        manifests.insert(
            "crates/my-core/Cargo.toml".into(),
            manifest("[package]\nname = 'my-core'\n[workspace]"),
        );
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
    }

    #[test]
    fn unresolved_and_inactive_dependencies_are_boundaries() {
        for dependency in [
            "",
            "[dependencies]\nmy-core = '1'",
            "[dependencies]\nmy-core = { workspace = true }",
            "[dependencies]\nmy-core = { path = '../my-core', optional = true }",
            "[dependencies]\nmy-core = { path = '../my-core', package = 'another' }",
            "[dependencies]\nmy-core = { path = '../my-core', version = '2' }",
            "[dependencies]\nmy-core = { path = '../somewhere-else' }",
            "[dependencies]\nmy-core = { path = '../../../crates/my-core' }",
            "[dependencies]\nmy-core = { path = '/crates/my-core' }",
            "[dependencies]\nmy-core = { path = '../link/../my-core' }",
            "[build-dependencies]\nmy-core = { path = '../my-core' }",
            "[target.'cfg(unix)'.dependencies]\nmy-core = { path = '../my-core' }",
        ] {
            assert_eq!(
                imports(&workspace(dependency), CALLER, CALLEE),
                None,
                "{dependency}"
            );
        }
    }

    #[test]
    fn test_only_edges_require_a_test_caller_and_library_target() {
        let mut manifests = workspace("[dev-dependencies]\nmy-core = { path = '../my-core' }");
        let test = "crates/app/tests/integration.rs";
        assert_eq!(
            imports(&manifests, test, CALLEE),
            Some(vec!["my_core".into()])
        );
        for source in [CALLER, "crates/app/src/tests.rs", "crates/app/build.rs"] {
            assert_eq!(imports(&manifests, source, CALLEE), None, "{source}");
        }
        for target in [
            "tests/integration.rs",
            "src/tests.rs",
            "examples/demo.rs",
            "src/main.rs",
            "src/bin/tool.rs",
            "build.rs",
        ] {
            assert_eq!(
                imports(&manifests, test, &format!("crates/my-core/{target}")),
                None,
                "{target}"
            );
        }
        manifests.insert("crates/app/Cargo.toml".into(), manifest(
            "[package]\nname = 'app'\nautotests = false\n[[test]]\nname = 'check'\npath = 'checks/check.rs'\n[dev-dependencies]\nmy-core = { path = '../my-core' }"
        ));
        assert_eq!(imports(&manifests, test, CALLEE), None);
        assert_eq!(
            imports(&manifests, "crates/app/checks/check.rs", CALLEE),
            Some(vec!["my_core".into()])
        );
    }

    #[test]
    fn custom_targets_do_not_expose_tests_or_programs_as_library_code() {
        let mut manifests = workspace("[dependencies]\nmy-core = { path = '../my-core' }");
        for (details, file) in [
            ("[lib]\npath = 'root.rs'", "examples/demo.rs"),
            ("[lib]\npath = 'src/engine.rs'", "src/lib.rs"),
            ("[lib]\nname = 'not-a-lib'", "src/lib.rs"),
            ("[lib]\nproc-macro = true", "src/lib.rs"),
            ("[lib]\ncrate-type = ['cdylib']", "src/lib.rs"),
            ("build = 'src/compile.rs'", "src/compile.rs"),
            (
                "[[test]]\nname = 'suite'\npath = 'src/suite.rs'",
                "src/suite.rs",
            ),
        ] {
            manifests.insert(
                "crates/my-core/Cargo.toml".into(),
                manifest(&format!("[package]\nname = 'my-core'\n{details}")),
            );
            assert_eq!(
                imports(&manifests, CALLER, &format!("crates/my-core/{file}")),
                None,
                "{details}"
            );
        }
    }

    #[test]
    fn custom_library_entry_cannot_double_as_an_automatic_target() {
        for (entry, section) in [
            ("tests/api.rs", "dev-dependencies"),
            ("tests/api/main.rs", "dev-dependencies"),
            ("src/main.rs", "dependencies"),
            ("src/bin/helper.rs", "dependencies"),
        ] {
            let mut manifests = workspace(&format!(
                "[lib]\npath = '{entry}'\n[{section}]\nmy-core = {{ path = '../my-core' }}"
            ));
            let source = format!("crates/app/{entry}");
            assert_eq!(imports(&manifests, &source, CALLEE), None, "{entry}");
            manifests.insert(
                "crates/app/Cargo.toml".into(),
                manifest(&format!("[package]\nname = 'app'\n[lib]\npath = '{entry}'")),
            );
            manifests.insert(
                "crates/my-core/Cargo.toml".into(),
                manifest("[package]\nname = 'my-core'\n[dependencies]\napp = { path = '../app' }"),
            );
            assert_eq!(imports(&manifests, CALLEE, &source), None, "{entry}");
        }
    }

    #[test]
    fn optional_target_dependency_needs_both_platform_and_feature_evidence() {
        let manifests = workspace(
            r#"[features]
default = ["formats"]
formats = ["codec"]
codec = ["dep:my-core"]
[target.'cfg(target_os = "linux")'.dependencies]
my-core = { path = "../my-core", optional = true }"#,
        );
        let linux = "x86_64-unknown-linux-gnu";
        let windows = "x86_64-pc-windows-msvc";
        for (target, features, no_defaults, enabled) in [
            (Some(linux), vec!["codec"], true, true),
            (Some(linux), vec![], true, false),
            (Some(linux), vec![], false, true),
            (Some(windows), vec!["codec"], true, false),
            (None, vec!["codec"], true, false),
            (Some(linux), vec!["my-core"], true, false),
        ] {
            let options = serde_json::json!({"cargo": {
                "buildScripts": {"enable": false}, "sysroot": null,
                "target": target, "features": features, "noDefaultFeatures": no_defaults
            }});
            let context = Context::from_options(Some(&options));
            assert_eq!(
                imports_with(&manifests, CALLER, CALLEE, &context),
                enabled.then(|| vec!["my_core".into()]),
                "{options}"
            );
            assert_eq!(imports_with(&manifests, CALLEE, CALLER, &context), None);
        }
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
    }

    #[test]
    fn unknown_target_cannot_disambiguate_a_conflicting_crate_name() {
        let manifests = workspace(
            "[dependencies]\nmy-core = { path = '../my-core' }\n[target.'cfg(unix)'.dependencies]\nmy_core = '1'",
        );
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
    }

    fn configured(manifests: &Manifests, cargo: serde_json::Value) -> Option<Vec<String>> {
        let options = serde_json::json!({ "cargo": cargo });
        imports_with(
            manifests,
            CALLER,
            CALLEE,
            &Context::from_options(Some(&options)),
        )
    }

    #[test]
    fn unknown_defaults_cannot_exclude_an_optional_competing_alias() {
        use serde_json::json;

        let manifests = workspace(
            "[features]\ndefault = ['dep:my_core']\n[dependencies]\nmy-core = { path = '../my-core' }\nmy_core = { version = '1', optional = true }",
        );
        let unspecified = json!({"features": []});
        let disabled = json!({"features": [], "noDefaultFeatures": true});
        let enabled = json!({"features": [], "noDefaultFeatures": false});
        assert_eq!(configured(&manifests, unspecified.clone()), None);
        assert_eq!(configured(&manifests, enabled), None);
        assert_eq!(
            configured(&manifests, disabled.clone()),
            Some(vec!["my_core".into()])
        );
        let options = |cargo| Context::from_options(Some(&json!({"cargo":cargo})));
        assert!(options(unspecified) != options(disabled));
    }

    #[test]
    fn explicit_targets_disambiguate_only_proven_inactive_aliases() {
        use serde_json::json;
        let linux = json!({"target": "x86_64-unknown-linux-gnu"});
        let windows = json!({"target": "x86_64-pc-windows-msvc"});
        let manifests = workspace(
            "[target.x86_64-unknown-linux-gnu.dependencies]\nmy-core = { path = '../my-core' }\n[target.'cfg(windows)'.dependencies]\nmy_core = '1'",
        );
        assert_eq!(
            configured(&manifests, linux.clone()),
            Some(vec!["my_core".into()])
        );
        assert_eq!(configured(&manifests, windows), None);
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
        for conflict in [
            "[target.'cfg(unix)'.dependencies]\nmy_core = '1'",
            "[target.'cfg(not(custom))'.dependencies]\nmy_core = '1'",
            "[target.'cfg(custom)'.dependencies]\nmy-core = { path = '../other' }",
            "[target.'cfg(unix)'.dependencies]\nmy-core = { version = '2' }",
        ] {
            let manifests = workspace(&format!(
                "[dependencies]\nmy-core = {{ path = '../my-core' }}\n{conflict}"
            ));
            assert_eq!(configured(&manifests, linux.clone()), None, "{conflict}");
        }
        let unrelated = workspace(
            "[dependencies]\nmy-core = { path = '../my-core' }\nother-lib = '1'\n[target.'cfg(not(custom))'.dependencies]\nother_lib = '1'",
        );
        assert_eq!(configured(&unrelated, linux), Some(vec!["my_core".into()]));
    }

    #[test]
    fn feature_closure_respects_renames_implicit_features_and_weak_forwards() {
        use serde_json::json;
        let dependency = "[dependencies]\ncodec-api = { path = '../my-core', package = 'my-core', optional = true }";
        for (definitions, selected, enabled) in [
            ("", json!(["codec-api"]), true),
            ("", json!([]), false),
            ("", json!(["my-core"]), false),
            ("", json!(["codec_api"]), false),
            ("", json!("all"), true),
            ("main = ['codec-api']", json!(["app/main"]), true),
            ("main = ['codec-api']", json!(["other/main"]), false),
            ("main = ['codec-api/fast']", json!(["main"]), true),
            ("main = ['codec-api?/fast']", json!(["main"]), false),
            ("main = ['dep:codec-api']", json!(["codec-api"]), false),
            ("main = ['dep:codec-api']", json!("all"), true),
            (
                "main = ['dep:codec-api']\ncodec-api = []",
                json!(["codec-api"]),
                false,
            ),
            ("main = ['other']\nother = ['main']", json!(["main"]), false),
            (
                "main = ['other']\nother = ['main', 'dep:codec-api']",
                json!(["main"]),
                true,
            ),
            ("main = ['dep:codec-api', 12]", json!(["main"]), false),
        ] {
            let mut manifests = workspace(&format!("{dependency}\n[features]\n{definitions}"));
            manifests.insert(
                "crates/my-core/Cargo.toml".into(),
                manifest("[package]\nname = 'my-core'\n[features]\nfast = []"),
            );
            let cargo = json!({"features": selected, "noDefaultFeatures": true});
            assert_eq!(
                configured(&manifests, cargo),
                enabled.then(|| vec!["codec_api".into()]),
                "{definitions}, {selected}"
            );
        }
    }

    #[test]
    fn inherited_optional_edges_still_check_membership_path_scope_and_version() {
        use serde_json::json;
        let mut manifests = workspace(
            "[features]\nformats = ['dep:api']\n[target.'cfg(all(unix,not(windows)))'.dependencies]\napi = { workspace = true, optional = true }",
        );
        let cargo = json!({"target": "aarch64-apple-darwin", "features": ["formats"]});
        for (extra, enabled) in [
            ("version = '1'", true),
            ("version = '2'", false),
            ("optional = true", false),
            ("git = 'unused'", false),
        ] {
            manifests.insert("Cargo.toml".into(), manifest(&format!(
                "[workspace]\nmembers = ['crates/*']\n[workspace.dependencies]\napi = {{ path = 'crates/my-core', package = 'my-core', {extra} }}"
            )));
            assert_eq!(
                configured(&manifests, cargo.clone()),
                enabled.then(|| vec!["api".into()]),
                "{extra}"
            );
        }
        for (members, path) in [
            ("crates/app", "crates/my-core"),
            ("crates/my-core", "crates/my-core"),
            ("crates/*", "other/../crates/my-core"),
            ("crates/*", "../crates/my-core"),
            ("crates/*", "crates/unrelated"),
        ] {
            manifests.insert("Cargo.toml".into(), manifest(&format!(
                "[workspace]\nmembers = ['{members}']\n[workspace.dependencies]\napi = {{ path = '{path}', package = 'my-core' }}"
            )));
            assert_eq!(configured(&manifests, cargo.clone()), None);
        }

        let test = "crates/app/tests/details.rs";
        let manifests =
            workspace("[target.'cfg(unix)'.dev-dependencies]\nmy-core = { path = '../my-core' }");
        let context = Context::from_options(Some(&json!({"cargo": cargo})));
        assert_eq!(imports_with(&manifests, CALLER, CALLEE, &context), None);
        assert_eq!(
            imports_with(&manifests, test, CALLEE, &context),
            Some(vec!["my_core".into()])
        );
    }

    #[test]
    fn conditional_edges_do_not_accept_overrides_or_guess_missing_options() {
        use serde_json::json;
        let conditional = workspace(
            "[features]\ndefault = ['dep:my-core']\n[target.'cfg(unix)'.dependencies]\nmy-core = { path = '../my-core', optional = true }",
        );
        let ordinary = workspace("[dependencies]\nmy-core = { path = '../my-core' }");
        let target = "x86_64-unknown-linux-gnu";
        let valid = json!({"target": target, "features": [], "noDefaultFeatures": false});
        assert_eq!(
            configured(&conditional, valid.clone()),
            Some(vec!["my_core".into()])
        );
        for invalid in [
            json!({"target": [target]}),
            json!({"target": "../custom.json"}),
            json!({"target": "not-a-linux-gnu"}),
            json!({"features": [null]}),
            json!({"features": ["../invalid"]}),
            json!({"features": ["dep:my-core"]}),
            json!({"noDefaultFeatures": "false"}),
            json!({"extraArgs": ["--all-features"]}),
            json!({"metadataExtraArgs": ["--filter-platform"]}),
            json!({"extraEnv": {"CARGO_BUILD_TARGET": target}}),
            json!({"configPath": "./custom.toml"}),
            json!({"cfgs": ["unix"]}),
            json!({"buildScripts": {"overrideCommand": ["custom"]}}),
        ] {
            let mut cargo = valid.clone();
            cargo
                .as_object_mut()
                .expect("options")
                .extend(invalid.as_object().expect("override").clone());
            assert_eq!(configured(&conditional, cargo.clone()), None, "{invalid}");
            assert_eq!(configured(&ordinary, cargo), Some(vec!["my_core".into()]));
        }
        for options in [
            json!({"cargo": valid, "cargo.features": ["default"]}),
            json!({"cargo": valid, "linkedProjects": ["project.json"]}),
            json!({"cargo": {"target": target}}),
            json!({"cargo": {"target": target, "features": []}}),
            json!({"cargo": {"features": [], "noDefaultFeatures": false}}),
        ] {
            let context = Context::from_options(Some(&options));
            assert_eq!(
                imports_with(&conditional, CALLER, CALLEE, &context),
                None,
                "{options}"
            );
        }
        let manifests = workspace(
            r#"[features]
codec = []
[target.'cfg(feature = "codec")'.dependencies]
my-core = { path = '../my-core' }"#,
        );
        assert_eq!(
            configured(&manifests, json!({"target": target, "features": ["codec"]})),
            None
        );
    }

    #[test]
    fn feature_limits_do_not_truncate_evidence_or_grant_unseen_dependencies() {
        use serde_json::json;
        let selected = json!({"features": ["enable"]});
        let edge = "'dep:my-core',";
        for (count, enabled) in [(MAX_FEATURE_EDGES, true), (MAX_FEATURE_EDGES + 1, false)] {
            let edges = edge.repeat(count);
            let manifests = workspace(&format!(
                "[dependencies]\nmy-core = {{ path = '../my-core', optional = true }}\n[features]\nenable = [{edges}]"
            ));
            assert_eq!(
                configured(&manifests, selected.clone()),
                enabled.then(|| vec!["my_core".into()])
            );
        }
        let manifests =
            workspace("[dependencies]\nmy-core = { path = '../my-core', optional = true }");
        let too_many = vec!["my-core"; MAX_FEATURES + 1];
        assert_eq!(configured(&manifests, json!({"features": too_many})), None);
    }

    #[test]
    fn conflicting_aliases_and_target_scopes_stop_tracing() {
        let manifests =
            workspace("[dependencies]\nmy-core = { path = '../my-core' }\nmy_core = '1'");
        assert_eq!(imports(&manifests, CALLER, CALLEE), None);
        for (target, file) in [
            ("name = 'suite'\npath = 'src/main.rs'", CALLER),
            (
                "name = 'api'\nrequired-features = ['network']",
                "crates/app/tests/api.rs",
            ),
        ] {
            let manifests = workspace(&format!(
                "[[test]]\n{target}\n[dev-dependencies]\nmy-core = {{ path = '../my-core' }}"
            ));
            assert_eq!(imports(&manifests, file, CALLEE), None, "{target}");
        }
    }

    #[test]
    fn inherited_version_and_alias_use_workspace_definitions() {
        let mut manifests = workspace("[dependencies]\napi.workspace = true");
        manifests.insert("Cargo.toml".into(), manifest(
            "[workspace]\nmembers = ['crates/*']\n[workspace.package]\nversion = '1.1.0'\n[workspace.dependencies]\napi = { path = 'crates/my-core', package = 'my-core', version = '1' }"
        ));
        manifests.insert(
            "crates/my-core/Cargo.toml".into(),
            manifest("[package]\nname = 'my-core'\nversion.workspace = true"),
        );
        assert_eq!(
            imports(&manifests, CALLER, CALLEE),
            Some(vec!["api".into()])
        );
        for extra in [
            "optional = true",
            "path = '../my-core'",
            "package = 'my-core'",
        ] {
            manifests.insert(
                "crates/app/Cargo.toml".into(),
                manifest(&format!(
                    "[package]\nname = 'app'\n[dependencies.api]\nworkspace = true\n{extra}"
                )),
            );
            assert_eq!(imports(&manifests, CALLER, CALLEE), None, "{extra}");
        }
    }

    #[test]
    fn same_package_and_manifest_free_siblings() {
        let mut manifests = workspace("");
        assert_eq!(
            imports(&manifests, CALLER, "crates/app/src/io/reader.rs"),
            Some(vec![])
        );
        manifests.insert(
            "crates/app/src/io/Cargo.toml".into(),
            manifest("[workspace]"),
        );
        assert_eq!(
            imports(&manifests, CALLER, "crates/app/src/io/reader.rs"),
            None
        );
        assert_eq!(imports(&manifests, "src/a.rs", "src/b.rs"), None);
        assert_eq!(
            imports(&Manifests::new(), "src/a.rs", "src/b.rs"),
            Some(vec![])
        );
        assert_eq!(imports(&Manifests::new(), "src/a.rs", "tests/b.rs"), None);
    }
}
