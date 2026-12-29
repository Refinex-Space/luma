use super::{Library, Module, ModuleKind, SourceKind, SourceRoot};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};
use yaml_rust2::{
    YamlLoader,
    parser::{Event, Parser},
};

pub(super) fn modules(root: &Path, manifests: &BTreeMap<PathBuf, String>) -> Vec<Module> {
    let mut cargo = Catalog::default();
    let mut npm = Catalog::default();
    for (file, text) in manifests {
        let Some(directory) = file.parent().filter(|path| {
            path.is_absolute()
                && path.starts_with(root)
                && !path.components().any(|part| part == Component::ParentDir)
        }) else {
            continue;
        };
        match file.file_name().and_then(|name| name.to_str()) {
            Some("Cargo.toml") => {
                let value: Value = toml::from_str(text).unwrap_or_default();
                if !value.is_object() || value.get("workspace").is_some() {
                    cargo.workspace(directory, value.get("workspace").and_then(Members::cargo));
                }
                cargo.manifests.insert(directory, value);
            }
            Some("package.json") => {
                let value: Value = serde_json::from_str(text).unwrap_or_default();
                if !value.is_object() || value.get("workspaces").is_some() {
                    npm.workspace(directory, value.get("workspaces").and_then(Members::npm));
                }
                npm.manifests.insert(directory, value);
            }
            Some("pnpm-workspace.yaml") => npm.workspace(directory, Members::pnpm(text)),
            _ => {}
        }
    }

    let mut modules = cargo_modules(&cargo);
    for (&directory, package) in &npm.manifests {
        if let Some((_, true)) = npm.membership(directory)
            && let Some(name) = package
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| npm_name(name))
        {
            modules.push(Module {
                directory: directory.to_owned(),
                name: name.to_owned(),
                kind: ModuleKind::Npm,
                manifest: Some(directory.join("package.json")),
                roots: npm_roots(&npm, directory, package),
                libraries: npm_libraries(package),
            });
        }
    }
    modules.sort_by(|left, right| {
        left.directory
            .cmp(&right.directory)
            .then(left.kind.cmp(&right.kind))
    });
    modules
}

#[derive(Default)]
struct Catalog<'a> {
    manifests: BTreeMap<&'a Path, Value>,
    workspaces: BTreeMap<&'a Path, Vec<Option<Members>>>,
}

impl<'a> Catalog<'a> {
    fn workspace(&mut self, directory: &'a Path, members: Option<Members>) {
        self.workspaces.entry(directory).or_default().push(members);
    }

    fn source_path(&self, directory: &Path, path: &str) -> Option<PathBuf> {
        let source = local_path(directory, directory, path)?;
        // Even a malformed or excluded nested package blocks a parent from
        // claiming one of its files as an explicit entry point.
        if source
            .ancestors()
            .take_while(|ancestor| *ancestor != directory)
            .any(|ancestor| {
                self.manifests.contains_key(ancestor) || self.workspaces.contains_key(ancestor)
            })
        {
            return None;
        }
        Some(source)
    }

    // A Cargo package outside the explicit globs can still be reached by a
    // member's path dependency. Excluded or unreadable packages cannot.
    fn membership(&self, directory: &'a Path) -> Option<(&'a Path, bool)> {
        let mut nearest = None;
        for ancestor in directory.ancestors() {
            let Some(declarations) = self.workspaces.get(ancestor) else {
                continue;
            };
            if ancestor != directory && declarations.iter().any(Option::is_none) {
                return None;
            }
            if nearest.is_some() {
                continue;
            }
            if ancestor == directory {
                nearest = Some((ancestor, true));
                continue;
            }
            let relative = directory.strip_prefix(ancestor).ok()?;
            let mut included = true;
            // If npm and pnpm both describe this workspace there is no
            // selected package manager here to settle a disagreement.
            for members in declarations.iter().flatten() {
                if relative
                    .ancestors()
                    .any(|parent| members.exclude.is_match(parent))
                {
                    return None;
                }
                included &= members.include.is_match(relative);
            }
            nearest = Some((ancestor, included));
        }
        Some(nearest.unwrap_or((directory, true)))
    }
}

struct Members {
    include: GlobSet,
    exclude: GlobSet,
}

impl Members {
    fn cargo(workspace: &Value) -> Option<Self> {
        let workspace = workspace.as_object()?;
        let mut patterns = Vec::new();
        for (key, excluded) in [("members", false), ("exclude", true)] {
            if let Some(entries) = workspace.get(key) {
                for entry in entries.as_array()? {
                    let path = entry.as_str()?;
                    if path.contains(['{', '}']) {
                        return None;
                    }
                    patterns.push((path, excluded));
                }
            }
        }
        Self::compile(patterns)
    }

    fn npm(workspaces: &Value) -> Option<Self> {
        let entries = workspaces
            .get("packages")
            .unwrap_or(workspaces)
            .as_array()?;
        let paths = entries
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        Self::javascript(paths)
    }

    fn pnpm(text: &str) -> Option<Self> {
        // YamlLoader expands aliases by copying values. Bound the nesting
        // and rule out alias expansion before constructing its document.
        let mut parser = Parser::new_from_str(text);
        let mut depth = 0usize;
        loop {
            match parser.next_token().ok()?.0 {
                Event::StreamEnd => break,
                Event::Alias(_) => return None,
                Event::MappingStart(..) | Event::SequenceStart(..) => {
                    depth += 1;
                    if depth > 64 {
                        return None;
                    }
                }
                Event::MappingEnd | Event::SequenceEnd => depth = depth.checked_sub(1)?,
                _ => {}
            }
        }
        let documents = YamlLoader::load_from_str(text).ok()?;
        let [document] = documents.as_slice() else {
            return None;
        };
        let paths = document["packages"]
            .as_vec()?
            .iter()
            .map(|value| value.as_str())
            .collect::<Option<Vec<_>>>()?;
        Self::javascript(paths)
    }

    fn javascript(paths: Vec<&str>) -> Option<Self> {
        Self::compile(paths.into_iter().map(|path| match path.strip_prefix('!') {
            Some(pattern) => (pattern, true),
            None => (path, false),
        }))
    }

    fn compile<'a>(patterns: impl IntoIterator<Item = (&'a str, bool)>) -> Option<Self> {
        let mut include = GlobSetBuilder::new();
        let mut exclude = GlobSetBuilder::new();
        for (pattern, excluded) in patterns {
            let pattern = pattern.trim_end_matches('/').trim_start_matches("./");
            if pattern == "." {
                continue;
            }
            if pattern.starts_with('!')
                || pattern.contains(['\\', ':', '\0'])
                || pattern
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
            {
                return None;
            }
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .ok()?;
            if excluded {
                exclude.add(glob);
            } else {
                include.add(glob);
            }
        }
        Some(Self {
            include: include.build().ok()?,
            exclude: exclude.build().ok()?,
        })
    }
}

fn local_path(directory: &Path, boundary: &Path, path: &str) -> Option<PathBuf> {
    if path.is_empty()
        || path.contains(['\\', ':', '*', '?', '#', '%'])
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let mut result = directory.to_owned();
    let mut descended = false;
    for part in Path::new(path).components() {
        match part {
            Component::CurDir => {}
            // An intermediate directory could be a symlink. Only allow ".."
            // to walk back over ancestors already checked by the caller.
            Component::ParentDir if !descended && result != boundary && result.pop() => {}
            Component::Normal(name) if name != "node_modules" && name != ".git" => {
                descended = true;
                result.push(name);
            }
            _ => return None,
        }
    }
    Some(result)
}

fn cargo_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn npm_name(name: &str) -> bool {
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

fn declaration(name: &str, scope: &str) -> Library {
    Library {
        name: name.to_owned(),
        binary: None,
        sources: None,
        test: matches!(scope, "devDependencies" | "dev-dependencies"),
        scope: Some(scope.to_owned()),
    }
}

fn cargo_modules(catalog: &Catalog<'_>) -> Vec<Module> {
    let mut candidates = BTreeMap::new();
    let mut queue = Vec::new();
    for (&directory, manifest) in &catalog.manifests {
        let Some(package) = manifest.get("package") else {
            continue;
        };
        let Some(name) = package
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| cargo_name(name))
        else {
            continue;
        };
        let Some((workspace, direct)) = catalog.membership(directory) else {
            continue;
        };
        if let Some(explicit) = package.get("workspace")
            && (directory == workspace
                || explicit
                    .as_str()
                    .and_then(|path| local_path(directory, workspace, path))
                    .as_deref()
                    != Some(workspace))
        {
            continue;
        }
        candidates.insert(directory, (workspace, name, manifest));
        if direct {
            queue.push(directory);
        }
    }

    let mut modules = Vec::new();
    while let Some(directory) = queue.pop() {
        let Some((workspace, name, manifest)) = candidates.remove(directory) else {
            continue;
        };
        let inherited = catalog
            .manifests
            .get(workspace)
            .and_then(|value| value.pointer("/workspace/dependencies"));
        let mut libraries = Vec::new();
        for scope in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(entries) = manifest.get(scope).and_then(Value::as_object) else {
                continue;
            };
            for (alias, entry) in entries {
                if !cargo_name(alias) {
                    continue;
                }
                let (entry, base) = match entry.get("workspace") {
                    Some(Value::Bool(true)) => {
                        let Some(declaration) = inherited.and_then(|table| table.get(alias)) else {
                            continue;
                        };
                        (declaration, workspace)
                    }
                    Some(_) => continue,
                    None => (entry, directory),
                };
                if entry.get("git").is_some() {
                    continue;
                }
                if let Some(path) = entry.get("path") {
                    let Some(path) = path
                        .as_str()
                        .and_then(|path| local_path(base, workspace, path))
                    else {
                        continue;
                    };
                    let target = entry
                        .get("package")
                        .and_then(Value::as_str)
                        .unwrap_or(alias);
                    if let Some((&member, (owner, member_name, _))) =
                        candidates.get_key_value(path.as_path())
                        && *owner == workspace
                        && *member_name == target
                    {
                        queue.push(member);
                    }
                } else if !entry
                    .get("version")
                    .unwrap_or(entry)
                    .as_str()
                    .is_some_and(|version| semver::VersionReq::parse(version).is_ok())
                {
                    continue;
                }
                libraries.push(declaration(alias, scope));
            }
        }
        modules.push(Module {
            directory: directory.to_owned(),
            name: name.to_owned(),
            kind: ModuleKind::Cargo,
            manifest: Some(directory.join("Cargo.toml")),
            roots: cargo_roots(catalog, directory, manifest),
            libraries,
        });
    }
    modules
}

fn npm_libraries(package: &Value) -> Vec<Library> {
    let mut libraries = Vec::new();
    for scope in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        let Some(entries) = package.get(scope).and_then(Value::as_object) else {
            continue;
        };
        for (name, entry) in entries {
            if npm_name(name)
                && entry.as_str().is_some_and(|value| {
                    !value.contains("://")
                        && !["git+", "git@", "github:"]
                            .iter()
                            .any(|prefix| value.starts_with(*prefix))
                })
            {
                libraries.push(declaration(name, scope));
            }
        }
    }
    libraries
}

fn source(directory: PathBuf, test: bool) -> SourceRoot {
    SourceRoot {
        directory,
        kind: SourceKind::Code,
        test,
        generated: false,
        source_set: None,
    }
}

fn cargo_roots(catalog: &Catalog<'_>, directory: &Path, manifest: &Value) -> Vec<SourceRoot> {
    let Some(package) = manifest.get("package") else {
        return Vec::new();
    };
    let enabled = |flag: &str| package.get(flag).is_none_or(|value| value == true);
    let mut roots = Vec::new();
    for (path, automatic, test) in [
        ("src", enabled("autolib") || enabled("autobins"), false),
        ("tests", enabled("autotests"), true),
        ("benches", enabled("autobenches"), true),
    ] {
        if automatic && let Some(path) = catalog.source_path(directory, path) {
            roots.push(source(path, test));
        }
    }
    for (section, test) in [
        ("lib", false),
        ("bin", false),
        ("test", true),
        ("bench", true),
        ("example", false),
    ] {
        let Some(targets) = manifest.get(section) else {
            continue;
        };
        let targets = if section == "lib" {
            std::slice::from_ref(targets)
        } else if let Some(targets) = targets.as_array() {
            targets.as_slice()
        } else {
            continue;
        };
        for target in targets {
            if let Some(path) = target.get("path").and_then(Value::as_str)
                && path.ends_with(".rs")
                && let Some(file) = catalog.source_path(directory, path)
            {
                roots.push(source(file, test));
            }
        }
    }
    // Keep conflicting test and production declarations so the tree can
    // mark the entry ambiguous instead of picking the first declaration.
    roots.sort_by(|a, b| a.directory.cmp(&b.directory).then(a.test.cmp(&b.test)));
    roots.dedup();
    roots
}

fn npm_roots(catalog: &Catalog<'_>, directory: &Path, manifest: &Value) -> Vec<SourceRoot> {
    let mut paths = ["main", "module", "source", "types", "typings", "bin"]
        .into_iter()
        .filter_map(|key| manifest.get(key)?.as_str())
        .collect::<Vec<_>>();
    if let Some(binaries) = manifest.get("bin").and_then(Value::as_object) {
        paths.extend(binaries.values().filter_map(Value::as_str));
    }
    let mut entries = manifest.get("exports").into_iter().collect::<Vec<_>>();
    while let Some(entry) = entries.pop() {
        match entry {
            Value::Object(values) => entries.extend(values.values()),
            Value::Array(values) => entries.extend(values),
            Value::String(path) if path.starts_with("./") => paths.push(path),
            _ => {}
        }
    }
    // An exported artifact proves neither where its sources live nor that
    // an adjacent file with a different extension is its implementation.
    let mut roots = paths
        .into_iter()
        .filter_map(|path| {
            let (stem, extension) = path.rsplit_once('.')?;
            if !matches!(
                extension,
                "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "vue" | "svelte"
            ) || stem.ends_with(".d")
                || path.split('/').any(|part| {
                    matches!(
                        part,
                        "dist"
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
            {
                return None;
            }
            Some(source(catalog.source_path(directory, path)?, false))
        })
        .collect::<Vec<_>>();
    roots.sort_by(|left, right| left.directory.cmp(&right.directory));
    roots.dedup();
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> &'static Path {
        if cfg!(windows) {
            Path::new("C:/repo")
        } else {
            Path::new("/repo")
        }
    }

    fn parse(entries: &[(&str, &str)]) -> Vec<Module> {
        let manifests = entries
            .iter()
            .map(|(path, text)| (root().join(path), text.to_string()))
            .collect();
        modules(root(), &manifests)
    }

    fn identities(modules: &[Module]) -> Vec<(&Path, &str, ModuleKind)> {
        modules
            .iter()
            .map(|module| {
                let directory = module.directory.strip_prefix(root()).expect("local module");
                (directory, module.name.as_str(), module.kind)
            })
            .collect()
    }

    #[test]
    fn cargo_members_belong_to_their_nearest_workspace() {
        let modules = parse(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = ['crates/*']\nexclude = ['crates/old']",
            ),
            (
                "crates/api/Cargo.toml",
                "[package]\nname='core'\nworkspace='../..'",
            ),
            ("crates/old/Cargo.toml", "[package]\nname='old'"),
            ("crates/nested/core/Cargo.toml", "[package]\nname='extra'"),
            ("tools/Cargo.toml", "[workspace]\nmembers = ['core']"),
            ("tools/core/Cargo.toml", "[package]\nname='core'"),
            ("tools/other/Cargo.toml", "[package]\nname='other'"),
        ]);
        assert_eq!(
            identities(&modules),
            [
                (Path::new("crates/api"), "core", ModuleKind::Cargo),
                (Path::new("tools/core"), "core", ModuleKind::Cargo),
            ]
        );
    }

    #[test]
    fn npm_includes_the_root_and_keeps_identical_names_separate() {
        let modules = parse(&[
            (
                "package.json",
                r#"{"name":"repo","workspaces":{"packages":["./apps/*/"]}}"#,
            ),
            ("apps/one/package.json", r#"{"name":"@shop/core"}"#),
            ("apps/two/package.json", r#"{"name":"@shop/core"}"#),
            ("apps/two/demo/package.json", r#"{"name":"nested"}"#),
            ("tools/package.json", r#"{"name":"other"}"#),
        ]);
        assert_eq!(
            identities(&modules),
            [
                (Path::new(""), "repo", ModuleKind::Npm),
                (Path::new("apps/one"), "@shop/core", ModuleKind::Npm),
                (Path::new("apps/two"), "@shop/core", ModuleKind::Npm),
            ]
        );
    }

    #[test]
    fn pnpm_uses_workspace_globs_and_exclusions_without_a_root_package() {
        let modules = parse(&[
            (
                "pnpm-workspace.yaml",
                "packages:\n  - 'apps/**'\n  - '!**/demo/**'\n",
            ),
            ("apps/site/package.json", r#"{"name":"site"}"#),
            ("apps/site/demo/sample/package.json", r#"{"name":"demo"}"#),
            ("fixtures/package.json", r#"{"name":"fixtures"}"#),
        ]);
        assert_eq!(
            identities(&modules),
            [(Path::new("apps/site"), "site", ModuleKind::Npm)]
        );
    }

    #[test]
    fn malformed_or_missing_manifests_never_create_a_package_from_a_directory() {
        let modules = parse(&[
            ("Cargo.toml", "[workspace]\nmembers = ['good', 'missing']"),
            ("good/Cargo.toml", "[package]\nname='good'"),
            (
                "bad/Cargo.toml",
                "[workspace]\nmembers = ['*']\nexclude = [false]",
            ),
            ("bad/foo/Cargo.toml", "[package]\nname='foo'"),
            (
                "other/Cargo.toml",
                "[package]\nname='other'\nworkspace='..'",
            ),
            (
                "package.json",
                r#"{"private":true,"workspaces":["apps/*",42]}"#,
            ),
            ("apps/demo/package.json", r#"{"name":"demo"}"#),
            ("fixtures/package.json", "{"),
            ("fixtures/one/package.json", r#"{"name":"one"}"#),
        ]);
        assert_eq!(
            identities(&modules),
            [(Path::new("good"), "good", ModuleKind::Cargo)]
        );
    }

    #[test]
    fn cargo_root_targets_can_be_files_and_disable_discovery() {
        let modules = parse(&[(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                autolib = false
                autobins = false
                autotests = false
                [workspace]
                [lib]
                path = "entry.rs"
                [[test]]
                name = "check"
                path = "checks/sample.rs"
                [[test]]
                name = "outside"
                path = "../elsewhere.rs"
            "#,
        )]);
        let [module] = modules.as_slice() else {
            panic!("one root package expected")
        };
        assert_eq!(module.manifest, Some(root().join("Cargo.toml")));
        assert!(module.roots.iter().any(|source| {
            source.directory == root().join("entry.rs")
                && !source.test
                && source.kind == SourceKind::Code
        }));
        assert!(module.roots.iter().any(|source| {
            source.directory == root().join("checks/sample.rs")
                && source.test
                && source.kind == SourceKind::Code
        }));
        assert!(!module.roots.iter().any(|source| {
            !source.directory.starts_with(root())
                || source
                    .directory
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                || source.directory == root()
                || source.directory == root().join("src")
                || source.directory == root().join("tests")
        }));
    }

    #[test]
    fn cargo_conflicting_target_roles_survive_projection() {
        let modules = parse(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            [lib]
            path = "code/entry.rs"
            [[test]]
            name = "check"
            path = "./code/entry.rs"
        "#,
        )]);
        let [module] = modules.as_slice() else {
            panic!("one package expected")
        };
        let roles = module
            .roots
            .iter()
            .filter(|entry| entry.directory == root().join("code/entry.rs"))
            .map(|entry| entry.test)
            .collect::<Vec<_>>();
        assert_eq!(roles, [false, true]);
    }

    #[test]
    fn npm_entries_and_declarations_are_not_writable_library_paths() {
        let modules = parse(&[(
            "package.json",
            r#"{
                "name":"web",
                "main":"./index.js",
                "module":"file:../other/index.js",
                "exports":{".":"./index.js","./helper":"./lib/helper.mjs","./other":"../other/index.js"},
                "dependencies":{"@shop/core":"workspace:*","../nested":"1","bad name":"2"},
                "devDependencies":{"lint":"^3"}
            }"#,
        )]);
        let [module] = modules.as_slice() else {
            panic!("one package expected")
        };
        assert_eq!(module.manifest, Some(root().join("package.json")));
        let mut paths = module
            .roots
            .iter()
            .map(|source| &source.directory)
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            [&root().join("index.js"), &root().join("lib/helper.mjs")]
        );
        assert_eq!(
            module.libraries,
            [
                Library {
                    name: "@shop/core".into(),
                    scope: Some("dependencies".into()),
                    binary: None,
                    sources: None,
                    test: false
                },
                Library {
                    name: "lint".into(),
                    scope: Some("devDependencies".into()),
                    binary: None,
                    sources: None,
                    test: true
                },
            ]
        );
    }

    #[test]
    fn npm_source_entries_do_not_claim_outputs_or_nested_packages() {
        let modules = parse(&[
            (
                "package.json",
                r#"{
                "name":"app",
                "main":"dist/index.js",
                "module":{"invalid":"src/other.ts"},
                "source":"src/index.ts",
                "types":"index.d.ts",
                "exports":{
                    ".":{"import":"./src/index.ts","default":"./build/index.js"},
                    "./nested":"./tools/demo/entry.js",
                    "./outside":"./../outside/index.js",
                    "./bad":"node:module",
                    "./wildcard":"./src/*.js"
                }
            }"#,
            ),
            ("tools/demo/package.json", r#"{"name":"demo"}"#),
        ]);
        let [app, demo] = modules.as_slice() else {
            panic!("both local packages expected");
        };
        assert_eq!(app.roots, [source(root().join("src/index.ts"), false)]);
        assert!(demo.roots.is_empty());
    }

    #[test]
    fn broken_ancestors_and_conflicting_workspaces_never_expand_membership() {
        let modules = parse(&[
            ("Cargo.toml", "[workspace"),
            ("nested/Cargo.toml", "[workspace]\n[package]\nname='nested'"),
            (
                "package.json",
                r#"{"name":"app","workspaces":["apps/*","only-npm"]}"#,
            ),
            (
                "pnpm-workspace.yaml",
                "packages: ['apps/*', 'only-pnpm', '!apps/old']",
            ),
            ("apps/live/package.json", r#"{"name":"live"}"#),
            ("apps/old/package.json", r#"{"name":"old"}"#),
            ("only-pnpm/package.json", r#"{"name":"only-pnpm"}"#),
            ("only-npm/package.json", r#"{"name":"only-npm"}"#),
            (
                "malformed/pnpm-workspace.yaml",
                "packages: &members ['*']\nother: *members",
            ),
            ("malformed/nested/package.json", r#"{"name":"nested"}"#),
        ]);
        assert_eq!(
            identities(&modules),
            [
                (Path::new(""), "app", ModuleKind::Npm),
                (Path::new("apps/live"), "live", ModuleKind::Npm),
            ]
        );
    }

    #[test]
    fn cargo_workspace_paths_prove_membership_but_never_resolve_a_library() {
        let modules = parse(&[
            (
                "Cargo.toml",
                r#"
                [workspace]
                members = ["app"]
                exclude = ["excluded"]
                [workspace.dependencies]
                core = { path = "shared/core" }
                unused = "3"
            "#,
            ),
            (
                "app/Cargo.toml",
                r#"
                [package]
                name = "app"
                [dependencies]
                core.workspace = true
                missing.workspace = true
                "../bad" = "1"
                [dev-dependencies]
                helpers = "2"
            "#,
            ),
            (
                "shared/core/Cargo.toml",
                "[package]\nname='core'\n[dependencies]\nexcluded={path='../../excluded'}",
            ),
            ("excluded/Cargo.toml", "[package]\nname='excluded'"),
        ]);
        assert_eq!(
            identities(&modules),
            [
                (Path::new("app"), "app", ModuleKind::Cargo),
                (Path::new("shared/core"), "core", ModuleKind::Cargo)
            ]
        );
        let app = modules.first().expect("app module");
        assert_eq!(
            app.libraries,
            [
                Library {
                    name: "core".into(),
                    scope: Some("dependencies".into()),
                    binary: None,
                    sources: None,
                    test: false
                },
                Library {
                    name: "helpers".into(),
                    scope: Some("dev-dependencies".into()),
                    binary: None,
                    sources: None,
                    test: true
                },
            ]
        );
        assert!(
            app.roots
                .iter()
                .any(|source| source.directory == root().join("app/src") && !source.test)
        );
        assert!(
            app.roots
                .iter()
                .any(|source| source.directory == root().join("app/tests") && source.test)
        );
    }

    #[test]
    fn cargo_local_edges_verify_aliases_and_do_not_bypass_ownership() {
        let modules = parse(&[
            ("Cargo.toml", "[workspace]\nmembers=['apps/app']"),
            (
                "apps/app/Cargo.toml",
                r#"
                [package]
                name = "app"
                [dependencies]
                renamed = { path = "../../libs/core", package = "core" }
                wrong = { path = "../../libs/other" }
                escaped = { path = "symlink/../../../other" }
                from_url = { git = "https://example.invalid/a" }
                [lib]
                path = "example/not-ours.rs"
            "#,
            ),
            ("apps/app/example/Cargo.toml", "[package]\nname='example'"),
            ("libs/other/Cargo.toml", "[package]\nname='other'"),
            (
                "libs/core/Cargo.toml",
                "[package]\nname='core'\n[dependencies]\napp={path='../../apps/app'}",
            ),
        ]);
        assert_eq!(
            identities(&modules),
            [
                (Path::new("apps/app"), "app", ModuleKind::Cargo),
                (Path::new("libs/core"), "core", ModuleKind::Cargo),
            ]
        );
        let app = modules.first().expect("application");
        assert!(
            app.roots
                .iter()
                .all(|entry| !entry.directory.starts_with(root().join("apps/app/example")))
        );
        assert!(
            app.libraries
                .iter()
                .all(|library| matches!(library.name.as_str(), "renamed" | "wrong"))
        );
    }
}
