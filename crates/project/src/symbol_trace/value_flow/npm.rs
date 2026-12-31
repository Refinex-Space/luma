use semver::{Comparator, Op, Version};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

#[path = "npm/tsconfig.rs"]
mod tsconfig;

type Manifests = BTreeMap<String, Arc<Value>>;

const MAX_PATTERNS: usize = 64;
const MAX_SPECIFIERS: usize = 64;
const MAX_EXPORT_DEPTH: usize = 8;

#[cfg(test)]
pub(super) fn imports(manifests: &Manifests, caller: &str, callee: &str) -> Option<Vec<String>> {
    imports_with(manifests, &Manifests::new(), caller, callee, false)
}

pub(super) fn imports_with(
    manifests: &Manifests,
    configurations: &Manifests,
    caller: &str,
    callee: &str,
    require: bool,
) -> Option<Vec<String>> {
    let caller_path = source_file(caller)?;
    let callee = source_file(callee)?;
    if caller_path.parent() == callee.parent()
        && !packages(manifests).any(|(directory, _)| caller_path.starts_with(directory))
    {
        return Some(Vec::new());
    }

    let caller_source = caller;
    let caller = Package::owner(manifests, caller_path)?;
    let callee = Package::owner(manifests, callee)?;
    let test_only = caller.test_only();
    if caller.directory == callee.directory {
        return (!is_test(callee.source) || test_only).then(Vec::new);
    }
    let (root, patterns) = caller.workspace?;
    if root != callee.workspace.as_ref()?.0 || callee.directory == root || is_test(callee.source) {
        return None;
    }
    let mut members = BTreeSet::new();
    for (directory, package) in packages(manifests) {
        if directory
            .strip_prefix(root)
            .is_ok_and(|path| member(path, &patterns))
            || directory == root && package.get("name").is_some()
        {
            let name = package.get("name")?.as_str()?;
            if !valid_name(name) || !members.insert(name) {
                return None;
            }
        }
    }
    let name = callee.value.get("name")?.as_str()?;
    let version = match callee.value.get("version") {
        Some(version) => Some(Version::parse(version.as_str()?).ok()?),
        None => None,
    };
    let resolution = tsconfig::resolve(configurations, caller_source, require)?;
    let suffixes = callee.exports(&resolution)?;
    let mut imports = Vec::new();
    for section in ["dependencies", "devDependencies"] {
        if section == "devDependencies" && !test_only {
            continue;
        }
        let Some(dependencies) = caller.value.get(section) else {
            continue;
        };
        for (key, dependency) in dependencies.as_object()? {
            if !valid_name(key)
                || key != name && members.contains(key.as_str())
                || caller
                    .value
                    .get("optionalDependencies")
                    .and_then(|deps| deps.get(key))
                    .is_some()
                || section == "devDependencies"
                    && caller
                        .value
                        .get("dependencies")
                        .and_then(|deps| deps.get(key))
                        .is_some()
            {
                continue;
            }
            let specifier = dependency.as_str()?;
            let matches = if let Some(alias) = specifier.strip_prefix("npm:") {
                alias
                    .strip_prefix(name)
                    .and_then(|suffix| suffix.strip_prefix('@'))
                    .is_some_and(|range| matches_version(version.as_ref(), range))
            } else if key != name {
                false
            } else if let Some(path) = specifier.strip_prefix("file:") {
                file_target(caller.directory, root, path, callee.directory)
            } else if let Some(range) = specifier.strip_prefix("workspace:") {
                range == "*" || matches_version(version.as_ref(), range)
            } else {
                matches_version(version.as_ref(), specifier)
            };
            if matches {
                // Several aliases can expose the same file under several subpaths.
                // Bound the product before allocating the strings for the AST check.
                if imports.len() + suffixes.len() > MAX_SPECIFIERS {
                    return None;
                }
                imports.extend(suffixes.iter().map(|suffix| format!("{key}{suffix}")));
            }
        }
    }
    imports.sort_unstable();
    (!imports.is_empty()).then_some(imports)
}

fn source_file(path: &str) -> Option<&Path> {
    if !relative(path)
        || path.contains('*')
        || !(path.ends_with(".ts") || path.ends_with(".tsx"))
        || path.ends_with(".d.ts")
        || path.ends_with(".d.tsx")
    {
        return None;
    }
    Some(Path::new(path))
}

fn relative(path: &str) -> bool {
    !path.contains(['\\', ':', '\0', '%', '?', '#'])
        && !path.split('/').any(|part| {
            matches!(
                part,
                "" | "."
                    | ".."
                    | "node_modules"
                    | "dist"
                    | "build"
                    | "target"
                    | "out"
                    | "coverage"
                    | "generated"
                    | "__generated__"
                    | ".next"
                    | ".nuxt"
                    | ".output"
            )
        })
}

fn is_test(path: &str) -> bool {
    path.split('/')
        .any(|part| matches!(part, "test" | "tests" | "__tests__"))
        || path
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with(".test") || stem.ends_with(".spec"))
}

fn possible_entry(entry: &Value, source: &str) -> bool {
    match entry {
        Value::Object(entries) => entries.values().any(|entry| possible_entry(entry, source)),
        Value::Null => false,
        Value::String(path) => {
            let path = path.strip_prefix("./").unwrap_or(path);
            if path.contains(['*', '\\', ':', '%', '?', '#'])
                || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            {
                return true;
            }
            // A legacy main can omit the extension or target JS that TypeScript
            // resolves to the adjacent .ts or .tsx source.
            let stem = source.rsplit_once('.').map_or(source, |(stem, _)| stem);
            let target = path
                .strip_suffix(".js")
                .or_else(|| path.strip_suffix(".jsx"))
                .unwrap_or(path);
            path == source || target == stem || stem.strip_suffix("/index") == Some(target)
        }
        _ => true,
    }
}

fn valid_name(name: &str) -> bool {
    let valid = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '_'])
            && part.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
            })
    };
    name.len() <= 214
        && !matches!(name, "node_modules" | "favicon.ico")
        && match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, name)| valid(scope) && valid(name)),
            None => valid(name),
        }
}

pub(super) fn patterns(value: &Value) -> Option<Vec<&str>> {
    let entries = value.get("packages").unwrap_or(value).as_array()?;
    if entries.is_empty() || entries.len() > MAX_PATTERNS {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let path = entry.as_str()?;
            let path = path.strip_prefix("./").unwrap_or(path);
            let path = path.strip_suffix('/').unwrap_or(path);
            let directory = path.strip_suffix("/*").unwrap_or(path);
            (relative(directory) && !directory.contains(['!', '*', '[', ']', '{', '}', '(', ')']))
                .then_some(path)
        })
        .collect()
}

fn member(directory: &Path, patterns: &[&str]) -> bool {
    patterns
        .iter()
        .any(|pattern| match pattern.strip_suffix("/*") {
            Some(prefix) => directory.parent() == Some(Path::new(prefix)),
            None => directory == Path::new(pattern),
        })
}

fn packages(manifests: &Manifests) -> impl Iterator<Item = (&Path, &Value)> {
    manifests.iter().filter_map(|(file, value)| {
        let file = Path::new(file);
        (file.file_name()? == "package.json").then_some((file.parent()?, value.as_ref()))
    })
}

struct Package<'a> {
    directory: &'a Path,
    value: &'a Value,
    source: &'a str,
    workspace: Option<(&'a Path, Vec<&'a str>)>,
}

impl<'a> Package<'a> {
    fn test_only(&self) -> bool {
        is_test(self.source)
            && !["main", "module", "types", "typings", "exports"]
                .iter()
                .filter_map(|key| self.value.get(key))
                .any(|entry| possible_entry(entry, self.source))
    }

    fn owner(manifests: &'a Manifests, source: &'a Path) -> Option<Self> {
        let ancestors =
            || packages(manifests).filter(|(directory, _)| source.starts_with(directory));
        let (directory, value) = ancestors().max_by_key(|(path, _)| path.as_os_str().len())?;
        value.as_object()?;
        let workspace = ancestors()
            .filter_map(|(root, package)| Some((root, package.get("workspaces")?)))
            .max_by_key(|(root, _)| root.as_os_str().len());
        let workspace = if let Some((root, entries)) = workspace {
            let patterns = patterns(entries)?;
            let package = directory.strip_prefix(root).ok()?;
            if !valid_name(value.get("name")?.as_str()?)
                || directory != root && !member(package, &patterns)
            {
                return None;
            }
            // A missing member manifest must not let the enclosing package
            // claim that member's sources as ordinary files of its own.
            if source
                .strip_prefix(root)
                .ok()?
                .ancestors()
                .skip(1)
                .take_while(|path| *path != package)
                .any(|path| member(path, &patterns))
            {
                return None;
            }
            Some((root, patterns))
        } else {
            None
        };
        Some(Self {
            directory,
            value,
            source: source.strip_prefix(directory).ok()?.to_str()?,
            workspace,
        })
    }

    fn exports(&self, resolution: &tsconfig::Resolution<'_>) -> Option<Vec<&'a str>> {
        let Some(exports) = self.value.get("exports") else {
            // Unlike exports, legacy entries can be redirected by typesVersions.
            if self.value.get("typesVersions").is_some() {
                return None;
            }
            let main = self
                .value
                .get("main")
                .or_else(|| self.value.get("module"))?;
            let matches = |entry: &Value| {
                entry
                    .as_str()
                    .is_some_and(|path| path.strip_prefix("./").unwrap_or(path) == self.source)
            };
            return (matches(main)
                && ["module", "types", "typings"]
                    .iter()
                    .all(|key| self.value.get(key).is_none_or(matches)))
            .then_some(vec![""]);
        };
        let Some(paths) = exports
            .as_object()
            .filter(|map| map.keys().any(|key| key.starts_with('.')))
        else {
            return exported(exports, self.source, resolution).then_some(vec![""]);
        };
        let mut suffixes = Vec::new();
        for (path, entry) in paths {
            let suffix = path.strip_prefix('.')?;
            if !suffix.is_empty() {
                let subpath = suffix.strip_prefix('/')?;
                if !relative(subpath) || subpath.contains('*') {
                    continue;
                }
            }
            if exported(entry, self.source, resolution) {
                suffixes.push(suffix);
            }
        }
        (!suffixes.is_empty()).then_some(suffixes)
    }
}

fn exported(entry: &Value, source: &str, resolution: &tsconfig::Resolution<'_>) -> bool {
    if let tsconfig::Resolution::Active(active) = resolution {
        return matches!(select(entry, source, active, 0), Selection::Selected);
    }
    let matches =
        |target: &Value| target.as_str().and_then(|path| path.strip_prefix("./")) == Some(source);
    if let Some(conditions) = entry.as_object() {
        // Without a usable project configuration, keep only the pre-existing
        // common value entry. A types-only export does not prove a value import.
        (conditions.contains_key("import") || conditions.contains_key("default"))
            && conditions.iter().all(|(condition, target)| {
                matches!(
                    condition.as_str(),
                    "import" | "default" | "require" | "types"
                ) && matches(target)
            })
    } else {
        matches(entry)
    }
}

fn valid_condition(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(',')
        && !name.chars().any(char::is_control)
        && !name.bytes().all(|byte| byte.is_ascii_digit())
}

enum Selection {
    Selected,
    NoMapping,
    Blocked,
}

fn select(entry: &Value, source: &str, active: &BTreeSet<&str>, depth: usize) -> Selection {
    if let Some(path) = entry.as_str()
        && path.strip_prefix("./") == Some(source)
    {
        return Selection::Selected;
    }
    let Some(conditions) = entry.as_object() else {
        // A different file, a null target and unsupported active targets all
        // prevent falling through to a later condition.
        return Selection::Blocked;
    };
    if depth >= MAX_EXPORT_DEPTH || conditions.keys().any(|name| !valid_condition(name)) {
        return Selection::Blocked;
    }
    // serde_json preserves the manifest's order. The active set has no priority.
    for (name, target) in conditions {
        let versioned = name.starts_with("types@");
        if !versioned && !active.contains(name.as_str()) {
            continue;
        }
        match select(target, source, active, depth + 1) {
            Selection::NoMapping => continue,
            // The TS version is unknown. Both taking this branch and skipping
            // it must lead to the same source before we can accept the edge.
            Selection::Selected if versioned => continue,
            result => return result,
        }
    }
    Selection::NoMapping
}

fn matches_version(version: Option<&Version>, range: &str) -> bool {
    let Some(version) = version else {
        return false;
    };
    if range == "*" {
        return version.pre.is_empty();
    }
    let Ok(mut comparator) = Comparator::parse(range) else {
        return false;
    };
    // A bare npm version pins every supplied component. Cargo defaults to a caret.
    if range.starts_with(|character: char| character.is_ascii_digit()) {
        comparator.op = Op::Exact;
    } else if !range.starts_with(['^', '~', '=']) {
        return false;
    }
    comparator.matches(version)
}

fn file_target(mut base: &Path, root: &Path, path: &str, target: &Path) -> bool {
    let mut path = path.strip_prefix("./").unwrap_or(path);
    // Only the two chains of ancestors have been checked for symlinks.
    // Never cancel a directory we haven't inspected with a later "..".
    while let Some(rest) = path.strip_prefix("../") {
        if base == root {
            return false;
        }
        let Some(parent) = base.parent() else {
            return false;
        };
        base = parent;
        path = rest;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    relative(path) && base.join(path) == target
}

#[cfg(test)]
mod npm_workspace {
    use super::*;
    use serde_json::json;

    const APP: &str = "repo/packages/app/src/view.tsx";
    const CORE: &str = "repo/packages/core/src/index.ts";
    const ROOT: &str = "repo/package.json";
    const CALLER: &str = "repo/packages/app/package.json";
    const CALLEE: &str = "repo/packages/core/package.json";

    fn workspace(dependency: &str) -> Manifests {
        BTreeMap::from([
            (ROOT.into(), Arc::new(json!({"workspaces": ["packages/*"]}))),
            (
                CALLER.into(),
                Arc::new(json!({
                    "name": "@shop/app", "dependencies": {"@shop/core": dependency}
                })),
            ),
            (
                CALLEE.into(),
                Arc::new(json!({
                    "name": "@shop/core", "version": "1.2.3",
                    "exports": {".": "./src/index.ts", "./price": "./src/price.tsx"}
                })),
            ),
        ])
    }

    fn conditional(exports: Value) -> Manifests {
        let mut manifests = workspace("^1");
        manifests.insert(
            CALLEE.into(),
            Arc::new(json!({
                "name": "@shop/core", "version": "1.2.3", "exports": exports
            })),
        );
        manifests
    }

    fn configuration(module: &str, conditions: &[&str]) -> Value {
        json!({
            "compilerOptions": {
                "module": module, "moduleResolution": "bundler", "customConditions": conditions
            },
            "include": ["packages/**/*.ts", "packages/**/*.tsx"]
        })
    }

    #[test]
    fn active_conditions_follow_manifest_order_and_match_the_exact_entry() {
        let manifest = conditional(json!({
            "./price": {
                "mobile": "./src/index.ts", "import": "./src/browser.ts",
                "require": "./src/server.ts", "default": "./src/fallback.ts"
            },
            "./other": {"import": "./src/browser.ts", "mobile": "./src/index.ts"}
        }));
        let imports_for = |configuration, target, require| {
            let configurations =
                BTreeMap::from([("repo/tsconfig.json".into(), Arc::new(configuration))]);
            imports_with(&manifest, &configurations, APP, target, require)
        };
        let mobile = configuration("ESNext", &["mobile"]);
        let browser = "repo/packages/core/src/browser.ts";
        let server = "repo/packages/core/src/server.ts";
        assert_eq!(
            imports_for(mobile.clone(), CORE, false),
            Some(vec!["@shop/core/price".into()])
        );
        assert_eq!(
            imports_for(mobile.clone(), browser, false),
            Some(vec!["@shop/core/other".into()])
        );
        assert_eq!(imports_for(mobile, CORE, true), None);
        let general = configuration("Preserve", &[]);
        assert_eq!(
            imports_for(general.clone(), browser, false),
            Some(vec!["@shop/core/other".into(), "@shop/core/price".into()])
        );
        assert_eq!(imports_for(general.clone(), CORE, false), None);
        assert_eq!(imports_for(general.clone(), server, false), None);
        assert_eq!(imports_for(general.clone(), browser, true), None);
        assert_eq!(
            imports_for(general, server, true),
            Some(vec!["@shop/core/price".into()])
        );
    }

    #[test]
    fn nested_conditions_only_fall_through_when_no_mapping_applies() {
        let configurations = BTreeMap::from([(
            "repo/tsconfig.json".into(),
            Arc::new(configuration("ESNext", &["mobile"])),
        )]);
        let selected = |entry| imports_with(&conditional(entry), &configurations, APP, CORE, false);
        for entry in [
            json!({"types": "./src/index.ts", "import": "./src/other.ts"}),
            json!({"default": "./src/index.ts", "types": "./src/other.ts"}),
            json!({"mobile": {"node": "./src/other.ts"}, "import": "./src/index.ts"}),
            json!({"browser": "./src/other.ts", "import": {"types": "./src/index.ts"}}),
            json!({"import": "./src/index.ts", "types@>=6": "./src/other.ts"}),
            json!({"types@>=6": "./src/index.ts", "default": "./src/index.ts"}),
        ] {
            assert_eq!(
                selected(entry.clone()),
                Some(vec!["@shop/core".into()]),
                "{entry}"
            );
        }
        for entry in [
            json!({"types@>=6": "./src/other.ts", "import": "./src/index.ts"}),
            json!({"types@>=6": "./src/index.ts", "import": "./src/other.ts"}),
            json!({"import": "./src/other.ts", "types": "./src/index.ts"}),
            json!({"types": "./src/index.d.ts", "default": "./src/index.ts"}),
            json!({"types": null, "default": "./src/index.ts"}),
            json!({"mobile": {"import": null}, "default": "./src/index.ts"}),
            json!({"mobile": ["./src/index.ts"], "default": "./src/index.ts"}),
            json!({"mobile": "./src/../src/index.ts", "default": "./src/index.ts"}),
            json!({"1": "./src/other.ts", "import": "./src/index.ts"}),
            json!({"import": {"./path": "./src/index.ts"}, "default": "./src/index.ts"}),
            json!({"./*": {"import": "./src/index.ts"}}),
        ] {
            assert_eq!(selected(entry.clone()), None, "{entry}");
        }
        let mut nested = json!("./src/index.ts");
        for _ in 0..MAX_EXPORT_DEPTH {
            nested = json!({"mobile": nested});
        }
        assert_eq!(selected(nested.clone()), Some(vec!["@shop/core".into()]));
        assert_eq!(
            selected(json!({"import": nested, "default": "./src/index.ts"})),
            None
        );
    }

    #[test]
    fn uncertain_options_do_not_select_a_branch_or_authorize_require() {
        let manifest = conditional(json!({
            ".": {"mobile": "./src/index.ts", "import": "./src/other.ts"},
            "./common": {"import": "./src/index.ts", "require": "./src/index.ts"}
        }));
        for configurations in [
            Manifests::new(),
            BTreeMap::from([(
                "repo/tsconfig.json".into(),
                Arc::new(configuration("NodeNext", &["mobile"])),
            )]),
        ] {
            assert_eq!(
                imports_with(&manifest, &configurations, APP, CORE, false),
                Some(vec!["@shop/core/common".into()])
            );
            assert_eq!(
                imports_with(&manifest, &configurations, APP, CORE, true),
                None
            );
            assert_eq!(
                imports_with(
                    &manifest,
                    &configurations,
                    APP,
                    "repo/packages/app/local.ts",
                    false
                ),
                Some(Vec::new())
            );
        }
    }

    #[test]
    fn explicit_redirections_can_invalidate_even_an_unconditional_entry() {
        let mut manifest = workspace("^1");
        for config in [
            json!({"extends": "./base.json"}),
            json!({"references": [{"path": "../other"}]}),
            json!({"compilerOptions": {"paths": {"@shop/core": ["./shadow.ts"]}}}),
            json!({"compilerOptions": {"baseUrl": "./src"}}),
            json!({"compilerOptions": {"moduleSuffixes": [".mobile", ""]}}),
            json!({"compilerOptions": {"resolvePackageJsonExports": false}}),
        ] {
            let configurations =
                Manifests::from([("repo/tsconfig.json".into(), Arc::new(config.clone()))]);
            assert_eq!(
                imports_with(&manifest, &configurations, APP, CORE, false),
                None,
                "{config}"
            );
            assert_eq!(
                imports_with(
                    &manifest,
                    &configurations,
                    APP,
                    "repo/packages/app/src/local.ts",
                    false
                ),
                Some(Vec::new())
            );
        }
        manifest.insert(
            CALLEE.into(),
            Arc::new(json!({
                "name": "@shop/core", "version": "1.2.3", "main": "./src/index.ts",
                "typesVersions": {">=6": {"*": ["alternate/*"]}}
            })),
        );
        assert_eq!(imports(&manifest, APP, CORE), None);
    }

    #[test]
    fn entry_and_subpath_are_specific_to_each_source() {
        let manifests = workspace("^1.0.0");
        assert_eq!(
            imports(&manifests, APP, CORE),
            Some(vec!["@shop/core".into()])
        );
        assert_eq!(
            imports(
                &manifests,
                "repo/packages/app/src/main.ts",
                "repo/packages/core/src/price.tsx"
            ),
            Some(vec!["@shop/core/price".into()])
        );
        assert_eq!(
            imports(&manifests, APP, "repo/packages/core/src/private.ts"),
            None
        );
        assert_eq!(imports(&manifests, CORE, APP), None);
    }

    #[test]
    fn aliases_and_unambiguous_conditions_return_only_declared_specifiers() {
        let mut manifests = workspace("");
        manifests.insert(
            CALLER.into(),
            Arc::new(json!({
                "name": "app", "dependencies": {
                    "api": "npm:@shop/core@^1.0.0",
                    "other": "npm:@other/core@^1.0.0",
                    "wrong": "npm:@shop/core@1.0.0"
                }
            })),
        );
        manifests.insert(
            CALLEE.into(),
            Arc::new(json!({
                "name": "@shop/core", "version": "1.2.3",
                "exports": {
                    ".": {"import": "./src/index.ts", "default": "./src/index.ts"},
                    "./price": {"types": "./src/index.ts", "import": "./src/index.ts"}
                }
            })),
        );
        assert_eq!(
            imports(&manifests, APP, CORE),
            Some(vec!["api".into(), "api/price".into()])
        );
    }

    #[test]
    fn unsupported_or_missing_exports_cannot_fall_back_to_main() {
        for exports in [
            json!(null),
            json!("./src/private.ts"),
            json!("./src/../src/index.ts"),
            json!({".": "./src/private.ts", "default": "./src/index.ts"}),
            json!({"./../escape": "./src/index.ts"}),
            json!({"./*": "./src/index.ts"}),
            json!({"./%2e%2e": "./src/index.ts"}),
            json!({"././x": "./src/index.ts"}),
            json!({"types": "./src/index.ts"}),
            json!({"browser": "./src/index.ts"}),
            json!({"import": "./src/index.ts", "default": "./src/other.ts"}),
            json!({"import": "./src/index.ts", "require": "./src/other.ts"}),
            json!(["./src/index.ts"]),
        ] {
            let mut manifests = workspace("workspace:*");
            manifests.insert(
                CALLEE.into(),
                Arc::new(json!({
                    "name": "@shop/core", "main": "./src/index.ts", "exports": exports
                })),
            );
            assert_eq!(imports(&manifests, APP, CORE), None, "{exports}");
        }
        let mut manifests = workspace("workspace:*");
        for (fields, expected) in [
            (json!({"name": "@shop/core"}), false),
            (
                json!({"name": "@shop/core", "types": "./src/index.ts"}),
                false,
            ),
            (json!({"name": "@shop/core", "main": "src/index.ts"}), true),
            (
                json!({"name": "@shop/core", "exports": "./src/index.ts"}),
                true,
            ),
            (
                json!({"name": "@shop/core", "exports": {"import": "./src/index.ts"}}),
                true,
            ),
        ] {
            manifests.insert(CALLEE.into(), Arc::new(fields.clone()));
            assert_eq!(
                imports(&manifests, APP, CORE).is_some(),
                expected,
                "{fields}"
            );
        }
    }

    #[test]
    fn local_identity_requires_the_matching_version_or_a_bounded_path() {
        for dependency in [
            "workspace:*",
            "workspace:^1.0.0",
            "1.2.3",
            "1.2",
            "1",
            "^1.0.0",
            "~1.2.0",
            "*",
            "file:../core",
        ] {
            assert_eq!(
                imports(&workspace(dependency), APP, CORE),
                Some(vec!["@shop/core".into()]),
                "{dependency}"
            );
        }
        for dependency in [
            "",
            "1.0.0",
            "1.2.2",
            "1.1",
            "^2.0.0",
            "~1.1.0",
            "workspace:^2.0.0",
            "workspace:latest",
            "latest",
            "npm:@else/core@^1.0.0",
            "npm:@shop/core",
            "file:../copy",
            "file:../link/../core",
            "file:../../../repo/packages/core",
            "file:/repo/packages/core",
            "file:..\\core",
            "https://registry.invalid/core",
            "git+ssh:core",
            "1.2.0 || ^1.0.0",
        ] {
            assert_eq!(
                imports(&workspace(dependency), APP, CORE),
                None,
                "{dependency}"
            );
        }
    }

    #[test]
    fn only_direct_dependencies_are_evidence_in_the_actual_call_direction() {
        let mut manifests = workspace("1.2.3");
        manifests.insert(
            CALLER.into(),
            Arc::new(json!({
                "name": "@shop/app", "dependencies": {"middle": "workspace:*"}
            })),
        );
        manifests.insert("repo/packages/middle/package.json".into(), Arc::new(json!({
            "name": "middle", "dependencies": {"@shop/core": "1.2.3"}, "exports": "./src/index.ts"
        })));
        let middle = "repo/packages/middle/src/index.ts";
        assert_eq!(
            imports(&manifests, APP, middle),
            Some(vec!["middle".into()])
        );
        assert_eq!(
            imports(&manifests, middle, CORE),
            Some(vec!["@shop/core".into()])
        );
        assert_eq!(imports(&manifests, APP, CORE), None);
        assert_eq!(imports(&manifests, CORE, middle), None);
        for section in ["peerDependencies", "optionalDependencies"] {
            manifests.insert(
                CALLER.into(),
                Arc::new(json!({
                    "name": "@shop/app", (section): {"@shop/core": "workspace:*"}
                })),
            );
            assert_eq!(imports(&manifests, APP, CORE), None);
        }
    }

    #[test]
    fn development_scope_depends_on_the_source_inside_its_own_package() {
        let mut manifests = workspace("");
        manifests.insert(
            CALLER.into(),
            Arc::new(json!({
                "name": "app", "devDependencies": {"@shop/core": "workspace:*"}
            })),
        );
        for path in [
            "test/view.ts",
            "tests/unit/view.ts",
            "src/__tests__/view.tsx",
            "src/view.test.ts",
            "src/view.spec.tsx",
        ] {
            assert!(
                imports(&manifests, &format!("repo/packages/app/{path}"), CORE).is_some(),
                "{path}"
            );
        }
        for path in [
            "testkit/view.ts",
            "src/contest.ts",
            "src/view.test.impl.ts",
            "src/view.tsx",
        ] {
            assert_eq!(
                imports(&manifests, &format!("repo/packages/app/{path}"), CORE),
                None,
                "{path}"
            );
        }
        let nested = manifests
            .into_iter()
            .map(|(path, value)| (format!("test/{path}"), value))
            .collect();
        assert_eq!(
            imports(&nested, &format!("test/{APP}"), &format!("test/{CORE}")),
            None
        );
    }

    #[test]
    fn production_entries_cannot_borrow_test_only_dependencies() {
        let mut manifests = workspace("");
        let caller = "repo/packages/app/tests/api.ts";
        for (field, entry) in [
            ("main", json!("tests/api.ts")),
            ("main", json!("./tests/api")),
            ("module", json!("./tests/api.ts")),
            ("types", json!("./tests/api.ts")),
            ("typings", json!("./tests/api.ts")),
            ("exports", json!("./tests/api.ts")),
            (
                "exports",
                json!({"./api": {"import": "./tests/api.ts", "default": "./src/api.ts"}}),
            ),
            (
                "exports",
                json!({"./api": ["./src/api.ts", "./tests/api.ts"]}),
            ),
            ("exports", json!({"./*": "./tests/*.ts"})),
        ] {
            manifests.insert(
                CALLER.into(),
                Arc::new(json!({
                    "name": "app", (field): entry, "devDependencies": {"@shop/core": "workspace:*"}
                })),
            );
            assert_eq!(imports(&manifests, caller, CORE), None, "{field} {entry}");
        }
        manifests.insert(CALLER.into(), Arc::new(json!({
            "name": "app", "exports": {".": "./src/api.ts"}, "devDependencies": {"@shop/core": "workspace:*"}
        })));
        assert_eq!(
            imports(&manifests, caller, CORE),
            Some(vec!["@shop/core".into()])
        );
    }

    #[test]
    fn production_cannot_reach_a_test_dependency_through_a_local_test() {
        let mut manifests = workspace("");
        manifests.insert(CALLER.into(), Arc::new(json!({
            "name": "app", "main": "./tests/entry.ts", "devDependencies": {"@shop/core": "workspace:*"}
        })));
        let test = "repo/packages/app/tests/api.ts";
        let entry = "repo/packages/app/tests/entry.ts";
        assert_eq!(imports(&manifests, APP, test), None);
        assert_eq!(imports(&manifests, entry, test), None);
        assert_eq!(imports(&manifests, test, APP), Some(Vec::new()));
        assert_eq!(
            imports(&manifests, test, "repo/packages/app/src/view.spec.tsx"),
            Some(Vec::new())
        );
        assert_eq!(
            imports(&manifests, test, CORE),
            Some(vec!["@shop/core".into()])
        );
    }

    #[test]
    fn membership_is_paired_and_an_unrelated_package_cannot_take_over() {
        let mut manifests = workspace("workspace:*");
        manifests.insert(
            ROOT.into(),
            Arc::new(json!({
                "workspaces": {"packages": ["./packages/core", "packages/app/"]}
            })),
        );
        let nonmember = manifests.get(CALLEE).cloned().expect("core fixture");
        manifests.insert("repo/sandbox/core/package.json".into(), nonmember.clone());
        assert!(imports(&manifests, APP, CORE).is_some());
        assert_eq!(
            imports(&manifests, APP, "repo/sandbox/core/src/index.ts"),
            None
        );
        manifests.insert(ROOT.into(), Arc::new(json!({"workspaces": ["packages/*"]})));
        manifests.insert("repo/packages/copy/package.json".into(), nonmember);
        assert_eq!(imports(&manifests, APP, CORE), None);
        manifests.remove("repo/packages/copy/package.json");
        manifests.insert(
            "repo/packages/core/src/package.json".into(),
            Arc::new(json!({"name": "nested"})),
        );
        assert_eq!(imports(&manifests, APP, CORE), None);
        manifests.remove("repo/packages/core/src/package.json");
        manifests.remove(ROOT);
        assert_eq!(imports(&manifests, APP, CORE), None);
    }

    #[test]
    fn a_workspace_root_needs_its_own_identity_and_cannot_absorb_missing_members() {
        let mut manifests = workspace("workspace:*");
        let source = "repo/src/main.ts";
        manifests.insert(
            ROOT.into(),
            Arc::new(json!({
                "workspaces": ["packages/*"], "dependencies": {"@shop/core": "file:./packages/core"}
            })),
        );
        assert_eq!(imports(&manifests, source, CORE), None);
        manifests.insert(ROOT.into(), Arc::new(json!({
            "name": "root", "workspaces": ["packages/*"], "dependencies": {"@shop/core": "file:./packages/core"}
        })));
        assert_eq!(
            imports(&manifests, source, CORE),
            Some(vec!["@shop/core".into()])
        );
        manifests.remove(CALLER);
        assert_eq!(imports(&manifests, APP, CORE), None);
        assert_eq!(imports(&manifests, source, APP), None);
        manifests.remove(CALLEE);
        assert_eq!(imports(&manifests, APP, CORE), None);
    }

    #[test]
    fn shadowed_and_invalid_dependency_keys_do_not_authorize_an_import() {
        let mut manifests = workspace("");
        for package in [
            json!({"name": "app", "dependencies": {"@shop/core": "^1"}, "optionalDependencies": {"@shop/core": "latest"}}),
            json!({"name": "app", "dependencies": {"@shop/core": "latest"}, "devDependencies": {"@shop/core": "^1"}}),
            json!({"name": "app", "dependencies": {"@shop/core/tool": "npm:@shop/core@^1"}}),
            json!({"name": "app", "dependencies": {"app": "npm:@shop/core@^1"}}),
            json!({"name": "app", "dependencies": {"../core": "npm:@shop/core@^1"}}),
            json!({"name": "app", "dependencies": {"@shop/core": "npm:@shop/core2@^1"}}),
        ] {
            manifests.insert(CALLER.into(), Arc::new(package.clone()));
            assert_eq!(
                imports(&manifests, "repo/packages/app/tests/view.test.tsx", CORE),
                None,
                "{package}"
            );
        }
    }

    #[test]
    fn unsupported_member_patterns_never_turn_into_an_open_workspace() {
        let mut manifests = workspace("workspace:*");
        for members in [
            json!(["packages/app"]),
            json!(["packages/core"]),
            json!(["*"]),
            json!(["**/*"]),
            json!(["packages/**"]),
            json!(["packages/*", "!packages/core"]),
            json!(["packages/*", "../other"]),
            json!(["packages/*", "/outside"]),
            json!(["packages/*", 1]),
            json!({"packages": "packages/*"}),
        ] {
            manifests.insert(ROOT.into(), Arc::new(json!({"workspaces": members})));
            assert_eq!(imports(&manifests, APP, CORE), None, "{members}");
        }
        assert_eq!(
            patterns(&json!(["./src/packages/*/", "apps/shop"])),
            Some(vec!["src/packages/*", "apps/shop"])
        );
    }

    #[test]
    fn same_package_and_manifest_free_siblings_are_local_only() {
        let empty = Manifests::new();
        assert_eq!(imports(&empty, "a.ts", "b.tsx"), Some(vec![]));
        assert_eq!(imports(&empty, "src/a.ts", "lib/a.ts"), None);
        let mut manifests = workspace("workspace:*");
        let other = "repo/packages/app/src/ui/view.ts";
        assert_eq!(imports(&manifests, APP, other), Some(vec![]));
        manifests.remove(ROOT);
        assert_eq!(imports(&manifests, APP, other), Some(vec![]));
        manifests.remove(CALLER);
        manifests.insert(ROOT.into(), Arc::new(json!({"workspaces": ["packages/*"]})));
        assert_eq!(imports(&manifests, APP, other), None);
        manifests.insert(CALLER.into(), Arc::new(json!(null)));
        assert_eq!(imports(&manifests, APP, other), None);
    }

    #[test]
    fn declarations_and_outputs_are_not_source_files_even_for_local_edges() {
        let manifests = workspace("workspace:*");
        for path in [
            "src/api.d.ts",
            "src/api.d.tsx",
            "src/main.js",
            "src/*.ts",
            "src/../main.ts",
            "node_modules/a/index.ts",
            "__generated__/lib.ts",
            "dist/index.ts",
            "build/types.ts",
            "out/types.ts",
            "generated/lib.ts",
            "src//lib.ts",
        ] {
            let path = format!("repo/packages/app/{path}");
            assert_eq!(imports(&manifests, APP, &path), None, "{path}");
            assert_eq!(imports(&manifests, &path, APP), None, "{path}");
        }
    }
}
