use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use semver::{Version, VersionReq};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use toml::Value;

type Manifests = BTreeMap<String, Arc<Value>>;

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

pub(super) fn imports(manifests: &Manifests, caller: &str, callee: &str) -> Option<Vec<String>> {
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
    let mut names = Vec::new();
    let mut aliases = BTreeMap::new();
    for section in ["dependencies", "dev-dependencies"] {
        if section == "dev-dependencies" && from != Target::Test {
            continue;
        }
        let Some(dependencies) = caller.manifest.value.get(section) else {
            continue;
        };
        for (key, dependency) in dependencies.as_table()? {
            let name = caller.import_name(key, dependency, &callee, workspace);
            // Cargo keys can coincide in Rust after hyphen normalization or
            // when a library target supplies a different name.
            for alias in std::iter::once(key.replace('-', "_")).chain(name.iter().cloned()) {
                if aliases.insert(alias, key).is_some_and(|other| other != key) {
                    return None;
                }
            }
            names.extend(name);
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

    fn import_name(
        &self,
        key: &str,
        dependency: &Value,
        callee: &Self,
        workspace: Manifest<'_>,
    ) -> Option<String> {
        if flag(dependency, "optional", false)? {
            return None;
        }
        let (base, dependency) = if dependency.get("workspace").is_some() {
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
        if flag(dependency, "optional", false)?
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
