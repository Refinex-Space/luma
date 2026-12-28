use super::{MAX_PATTERNS, Manifests, valid_condition};
use globset::{GlobBuilder, GlobSetBuilder};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

pub(super) enum Resolution<'a> {
    Active(BTreeSet<&'a str>),
    Common,
}

pub(super) fn resolve<'a>(
    configurations: &'a Manifests,
    caller: &str,
    require: bool,
) -> Option<Resolution<'a>> {
    // Select before validating. An unsupported child project cannot borrow
    // conditions from a different project higher up the directory tree.
    let nearest = configurations
        .iter()
        .filter_map(|(path, config)| {
            let prefix = path.strip_suffix("tsconfig.json")?;
            if !prefix.is_empty() && !prefix.ends_with('/') {
                return None;
            }
            Some((caller.strip_prefix(prefix)?, config.as_ref()))
        })
        .min_by_key(|(source, _)| source.len());
    if let Some((source, config)) = nearest {
        // Redirects can change the package identity or bypass exports entirely.
        // Even a common entry point cannot prove the binding in those cases.
        let options = config.get("compilerOptions");
        if config.get("extends").is_some()
            || config.get("references").is_some()
            || options.is_some_and(|options| {
                ["paths", "baseUrl", "moduleSuffixes"]
                    .iter()
                    .any(|key| options.get(key).is_some())
                    || options
                        .get("resolvePackageJsonExports")
                        .is_some_and(|flag| flag.as_bool() != Some(true))
                    || options
                        .get("noResolve")
                        .is_some_and(|flag| flag.as_bool() != Some(false))
            })
        {
            return None;
        }
        if let Some(active) = active_conditions(config, source, require) {
            return Some(Resolution::Active(active));
        }
    }
    (!require).then_some(Resolution::Common)
}

fn active_conditions<'a>(
    config: &'a Value,
    source: &str,
    require: bool,
) -> Option<BTreeSet<&'a str>> {
    for (key, value) in config.as_object()? {
        match key.as_str() {
            "compilerOptions" | "files" | "include" | "exclude" => {}
            "$schema" if value.is_string() => {}
            "typeAcquisition"
                if value.as_object()?.len() == 1 && !value.get("enable")?.as_bool()? => {}
            _ => return None,
        }
    }
    let options = config.get("compilerOptions")?.as_object()?;
    let module = options.get("module")?.as_str()?;
    let supported = module.eq_ignore_ascii_case("preserve")
        || !require && module.eq_ignore_ascii_case("esnext");
    let resolution = options.get("moduleResolution")?.as_str()?;
    if !supported || !resolution.eq_ignore_ascii_case("bundler") {
        return None;
    }
    let mut active = BTreeSet::from([
        "default",
        "types",
        if require { "require" } else { "import" },
    ]);
    for (key, value) in options {
        match key.as_str() {
            "module" | "moduleResolution" => {}
            "resolvePackageJsonExports" if value.as_bool()? => {}
            "noResolve" if !value.as_bool()? => {}
            "customConditions" => {
                for condition in entries(value)? {
                    let name = condition.as_str()?;
                    if !valid_condition(name)
                        || matches!(name, "import" | "require")
                        || name.starts_with("types@")
                    {
                        return None;
                    }
                    active.insert(name);
                }
            }
            "types" if entries(value)?.iter().all(Value::is_string) => {}
            "noEmit"
            | "allowImportingTsExtensions"
            | "strict"
            | "skipLibCheck"
            | "isolatedModules"
            | "esModuleInterop"
            | "verbatimModuleSyntax"
                if value.is_boolean() => {}
            "jsx"
                if matches!(
                    value.as_str()?.to_ascii_lowercase().as_str(),
                    "preserve" | "react" | "react-jsx" | "react-jsxdev" | "react-native"
                ) => {}
            "target" => {
                let target = value.as_str()?;
                if ![
                    "ES5", "ES6", "ES2015", "ES2016", "ES2017", "ES2018", "ES2019", "ES2020",
                    "ES2021", "ES2022", "ES2023", "ES2024", "ESNext",
                ]
                .iter()
                .any(|known| target.eq_ignore_ascii_case(known))
                {
                    return None;
                }
            }
            _ => return None,
        }
    }
    includes(config, source)?.then_some(active)
}

fn includes(config: &Value, source: &str) -> Option<bool> {
    let files = config.get("files");
    let mut listed = false;
    if let Some(files) = files {
        for file in entries(files)? {
            listed |= project_path(file)? == source;
        }
    }
    let included = match config.get("include") {
        Some(patterns) => matches_patterns(patterns, source, false)?,
        None => files.is_none(),
    };
    let excluded = match config.get("exclude") {
        Some(patterns) => matches_patterns(patterns, source, true)?,
        None => false,
    };
    // TypeScript wildcards skip hidden directories and package folders.
    let ordinary = !source.split('/').any(|part| {
        part.starts_with('.')
            || matches!(part, "bower_components" | "jspm_packages" | "node_modules")
    });
    Some(listed || included && !excluded && ordinary)
}

fn entries(value: &Value) -> Option<&[Value]> {
    let entries = value.as_array()?;
    (entries.len() <= MAX_PATTERNS).then_some(entries)
}

fn project_path(value: &Value) -> Option<&str> {
    let path = value.as_str()?;
    let path = path.strip_prefix("./").unwrap_or(path);
    (path.len() <= 1024
        && !path.contains(['\\', ':', '\0', '%', '?', '#', '[', ']', '{', '}', '!'])
        && !path.split('/').any(|part| matches!(part, "" | "." | "..")))
    .then_some(path)
}

fn matches_patterns(patterns: &Value, source: &str, exclude: bool) -> Option<bool> {
    let mut globs = GlobSetBuilder::new();
    for entry in entries(patterns)? {
        let path = project_path(entry)?;
        let last = path.rsplit('/').next()?;
        if last == "**"
            || path
                .split('/')
                .any(|part| part != "**" && part.contains("**"))
        {
            return None;
        }
        let directory;
        let pattern = if last.contains(['.', '*']) {
            path
        } else {
            directory = format!("{path}/**/*");
            &directory
        };
        globs.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .ok()?,
        );
    }
    let globs = globs.build().ok()?;
    Some(
        globs.is_match(source)
            || exclude
                && Path::new(source)
                    .ancestors()
                    .skip(1)
                    .any(|directory| globs.is_match(directory)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    const CALLER: &str = "packages/app/src/main.tsx";

    fn conditions<'a>(
        configurations: &'a Manifests,
        caller: &str,
        require: bool,
    ) -> Option<BTreeSet<&'a str>> {
        let Resolution::Active(conditions) = resolve(configurations, caller, require)? else {
            return None;
        };
        Some(conditions)
    }

    #[test]
    fn configuration_belongs_to_the_caller_and_never_skips_a_nearer_one() {
        let mut configurations = Manifests::from([
            (
                "tsconfig.json".into(),
                Arc::new(json!({
                    "compilerOptions": {
                        "moduleResolution": "Bundler", "module": "ESNext", "target": "ES2022",
                        "jsx": "preserve", "types": [], "noEmit": true,
                        "allowImportingTsExtensions": true, "customConditions": ["desktop"]
                    },
                    "include": ["packages/**/*.ts", "packages/**/*.tsx"],
                    "typeAcquisition": {"enable": false}
                })),
            ),
            ("packages/other/tsconfig.json".into(), Arc::new(Value::Null)),
        ]);
        assert_eq!(
            conditions(&configurations, CALLER, false),
            Some(BTreeSet::from(["desktop", "default", "types", "import"]))
        );
        let nearer = "packages/app/tsconfig.json";
        let options = json!({"moduleResolution": "bundler", "module": "preserve"});
        configurations.insert(
            nearer.into(),
            Arc::new(json!({"compilerOptions": options, "include": ["./src"]})),
        );
        assert_eq!(
            conditions(&configurations, CALLER, true),
            Some(BTreeSet::from(["default", "types", "require"]))
        );
        for config in [
            Value::Null,
            json!({"compilerOptions": options, "extends": "../base.json"}),
            json!({"compilerOptions": options, "references": [{"path": "../base"}]}),
            json!({"compilerOptions": options, "include": ["src/**/*.ts"]}),
            json!({"compilerOptions": options, "exclude": ["**/src"]}),
            json!({"compilerOptions": options, "files": ["other.ts"]}),
            json!({"compilerOptions": options, "include": ["../**/*.tsx"]}),
            json!({"compilerOptions": options, "include": [false]}),
            json!({"compilerOptions": options, "exclude": "src"}),
        ] {
            configurations.insert(nearer.into(), Arc::new(config.clone()));
            assert_eq!(conditions(&configurations, CALLER, false), None, "{config}");
        }
    }

    #[test]
    fn only_known_resolution_options_and_conditions_are_evidence() {
        for (key, value) in [
            ("module", json!("CommonJS")),
            ("moduleResolution", json!("NodeNext")),
            ("resolvePackageJsonExports", json!(false)),
            ("paths", json!({"*": ["src/*"]})),
            ("baseUrl", json!(".")),
            ("moduleSuffixes", json!([".ios", ""])),
            ("customConditions", json!(["mobile", null])),
            ("customConditions", json!("mobile")),
            ("customConditions", json!([".invalid"])),
            ("customConditions", json!(["2"])),
            ("customConditions", json!(["require"])),
            ("unknownOption", json!(true)),
        ] {
            let mut options = json!({"module": "ESNext", "moduleResolution": "bundler"});
            options[key] = value;
            let configurations = Manifests::from([(
                "tsconfig.json".into(),
                Arc::new(json!({"compilerOptions": options})),
            )]);
            assert_eq!(
                conditions(&configurations, CALLER, false),
                None,
                "{options}"
            );
        }
    }

    #[test]
    fn files_are_explicit_and_excludes_only_filter_include_patterns() {
        for (membership, expected) in [
            (json!({}), true),
            (
                json!({"files": ["./src/main.tsx"], "exclude": ["src"]}),
                true,
            ),
            (
                json!({"files": ["other.ts"], "include": ["src/*.tsx"]}),
                true,
            ),
            (
                json!({"include": ["src/**/*.tsx"], "exclude": ["other"]}),
                true,
            ),
            (json!({"include": []}), false),
            (json!({"include": ["*.tsx"]}), false),
            (json!({"files": ["src/*.tsx"]}), false),
            (json!({"exclude": ["**/*.tsx"]}), false),
            (json!({"exclude": ["*"]}), false),
        ] {
            assert_eq!(
                includes(&membership, "src/main.tsx"),
                Some(expected),
                "{membership}"
            );
        }
    }
}
