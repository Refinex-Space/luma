use super::inspection::regular_path;
use super::*;
use regex::Regex;
use std::sync::LazyLock;

fn minimum_lombok(jdk: u32) -> Option<u32> {
    // First published support in the upstream Lombok changelog. Do not
    // extrapolate an unsupported version from a newer Java language level.
    match jdk {
        17 => Some(22),
        18 => Some(24),
        19 => Some(26),
        20 => Some(28),
        21 => Some(30),
        22 => Some(32),
        23 => Some(36),
        24 => Some(38),
        25 => Some(40),
        26 => Some(46),
        _ => None,
    }
}

fn lombok_version(value: &str) -> Option<u32> {
    value.strip_prefix("1.18.")?.parse().ok()
}

fn compiler_location(line: &str) -> Option<(&Path, lsp::Position)> {
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:\[ERROR\]\s+)?(.+\.java):(?:\[(\d+),(\d+)\]|(\d+):)")
            .expect("fixed compiler location pattern")
    });
    let fields = DIAGNOSTIC.captures(line)?;
    let row = fields
        .get(2)
        .or_else(|| fields.get(4))?
        .as_str()
        .parse::<u32>()
        .ok()?
        .checked_sub(1)?;
    let column = if let Some(value) = fields.get(3) {
        value.as_str().parse::<u32>().ok()?.checked_sub(1)?
    } else {
        0
    };
    Some((
        Path::new(fields.get(1)?.as_str()),
        lsp::Position::new(row, column),
    ))
}

impl ProcessingReport {
    pub(super) async fn configuration(&mut self, scope: &Scope, module: &JavaModule) {
        if scope.stale {
            self.incomplete = true;
            self.issue(
                i18n::t("Maven configuration has changed"),
                i18n::t("Sync Maven and check the compiler plugin configuration."),
            );
        }
        let sets = if scope.stale {
            &[]
        } else {
            scope.model.annotation_processing(&scope.module)
        };
        let sets = sets
            .iter()
            .filter(|set| set.test == scope.root.test && set.source_set == self.source_set)
            .collect::<Vec<_>>();
        if sets.is_empty() {
            self.incomplete = true;
            match module.kind {
                JavaProjectKind::Gradle => self.issue(
                    i18n::t("Gradle processor path unavailable"),
                    i18n::t("Import from Gradle to inspect the compile task."),
                ),
                JavaProjectKind::Maven => self.issue(
                    i18n::t("No explicit Maven processor path"),
                    i18n::t("Sync Maven and check the compiler plugin configuration."),
                ),
                _ => self.issue(
                    i18n::t("Processor path not reported"),
                    i18n::t("Only JDT declarations are available."),
                ),
            }
        }
        let selected = scope
            .compiler
            .as_ref()
            .and_then(|home| {
                java_runtime::inspect_jdk(
                    home,
                    std::slice::from_ref(&scope.model.root.to_path_buf()),
                )
                .ok()
            })
            .map(|jdk| jdk.major);
        let runner = scope.runner.as_deref().and_then(|v| {
            v.strip_prefix("1.")
                .unwrap_or(v)
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        });
        let mut seen = BTreeSet::new();
        for set in sets.iter().take(64) {
            self.incomplete |= set.incomplete;
            if let Some(mode) = &set.proc_mode {
                self.row(
                    RowKind::Processor,
                    format!("-proc:{mode}"),
                    set.source_set.clone(),
                );
                if mode == "none" {
                    self.issue(
                        i18n::t("Annotation processing is disabled"),
                        i18n::t("Existing outputs may be stale."),
                    );
                    continue;
                }
            }
            let compiler = set.compiler.or_else(|| {
                (module.kind == JavaProjectKind::Maven)
                    .then_some(selected.or(runner))
                    .flatten()
            });
            if let Some(compiler) = compiler {
                self.row(
                    RowKind::Processor,
                    if set.compiler.is_some() {
                        i18n::t("Gradle compiler")
                    } else if selected.is_some() {
                        i18n::t("Configured compiler")
                    } else {
                        i18n::t("Maven runner JVM")
                    },
                    format!("JDK {compiler}"),
                );
            }
            let mut providers = set.providers.iter().cloned().collect::<BTreeSet<_>>();
            let mut lombok = None;
            let mut mapper = false;
            let mut binding = false;
            for key in set.path.iter().take(128) {
                if let Some(version) = key.strip_prefix("org.projectlombok:lombok:") {
                    lombok = lombok_version(version);
                }
                mapper |= key == "org.mapstruct:mapstruct-processor"
                    || key.starts_with("org.mapstruct:mapstruct-processor:");
                binding |= key == "org.projectlombok:lombok-mapstruct-binding"
                    || key.starts_with("org.projectlombok:lombok-mapstruct-binding:");
                if !seen.insert(key.clone()) {
                    continue;
                }
                self.row(
                    RowKind::Processor,
                    key,
                    if module.kind == JavaProjectKind::Gradle {
                        i18n::t("Gradle processor path")
                    } else {
                        i18n::t("Effective POM · processor path")
                    },
                );
                if let Some(repo) = scope.repository.as_ref() {
                    match crate::maven::archive::processor_services(repo, key).await {
                        Ok(names) => providers.extend(names),
                        Err(_) => {
                            self.incomplete = true;
                            self.issue(
                                i18n::t("Processor metadata unavailable in the local repository"),
                                key,
                            );
                        }
                    }
                }
            }
            self.incomplete |= set.path.len() > 128;
            for class in &set.processors {
                self.row(RowKind::Processor, class, i18n::t("Explicit processor"));
            }
            for name in providers {
                self.row(
                    RowKind::Processor,
                    name,
                    i18n::t("JSR 269 service provider"),
                );
            }
            if let (Some(version), Some(jdk)) = (lombok, compiler)
                && let Some(min) = minimum_lombok(jdk)
                && version < min
            {
                self.issue(
                    i18n::t("Check Lombok against the compiler JDK"),
                    format!("Lombok 1.18.{version} · JDK {jdk} · ≥ 1.18.{min}"),
                );
            }
            if mapper && lombok.is_some_and(|v| v >= 16) && !binding {
                self.issue(
                    i18n::t("Check the Lombok and MapStruct binding"),
                    "org.projectlombok:lombok-mapstruct-binding",
                );
            }
            if !mapper
                && !set.path.is_empty()
                && module.libraries.iter().any(|lib| {
                    lib.binary
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy().starts_with("mapstruct-"))
                })
            {
                self.issue(
                    i18n::t("Check for a missing MapStruct processor"),
                    i18n::t("Existing outputs may be stale."),
                );
            }
        }
        self.incomplete |= sets.len() > 64;
        if scope.failed {
            self.incomplete = true;
            self.issue(
                i18n::t("Maven build failed"),
                i18n::t("Existing outputs may be stale."),
            );
            let mut locations = BTreeSet::new();
            for line in &scope.errors {
                let Some((path, position)) = compiler_location(line) else {
                    continue;
                };
                if path.starts_with(&scope.module)
                    && locations.insert((path, position))
                    && matches!(scope.model.owners(path),[owner] if owner.module==scope.module && owner.kind==JavaPathKind::Root(JavaRootKind::Source))
                {
                    self.link(
                        scope,
                        RowKind::Diagnostic,
                        i18n::t("Compiler error · see Maven Console").to_owned(),
                        path.to_owned(),
                        lsp::Range::new(position, position),
                    );
                }
            }
        }
    }

    pub(super) fn outputs(&mut self, scope: &Scope, module: &JavaModule) {
        let mut shown = self
            .rows
            .iter()
            .filter_map(|r| r.location.as_ref().map(|location| location.path.clone()))
            .collect::<BTreeSet<_>>();
        let mut remaining = 8192usize;
        let mut bytes = 16 * 1024 * 1024u64;
        let active_source_set = self.source_set.clone();
        for root in module.roots.iter().filter(|r| {
            r.kind == JavaRootKind::Source
                && r.test == scope.root.test
                && r.source_set
                    .as_deref()
                    .is_none_or(|s| s == active_source_set)
                && scope.model.valid_generated_root(module, r)
        }) {
            if !scope.allows(&root.path) {
                self.incomplete = true;
                continue;
            }
            let title = root
                .path
                .strip_prefix(&scope.module)
                .unwrap_or(&root.path)
                .display()
                .to_string();
            let origin = if root.generated == Some(JavaOrigin::Jdt) {
                "JDT LS"
            } else {
                match module.kind {
                    JavaProjectKind::Maven => "Maven",
                    _ => "Gradle",
                }
            };
            let (files, complete) = scope.access.files(&root.path, &mut remaining, |_| {});
            self.incomplete |= !complete;
            self.row(
                RowKind::Root,
                title,
                format!("{origin} · {} · {} Java", self.source_set, files.len()),
            );
            for (path, (size, _)) in files {
                if !scope
                    .model
                    .generated_java_root(&path)
                    .is_some_and(|r| r.path == root.path)
                {
                    continue;
                }
                if size > bytes {
                    self.incomplete = true;
                    break;
                }
                bytes -= size;
                if !shown.insert(path.clone()) {
                    continue;
                }
                if shown.len() > 512 {
                    self.incomplete = true;
                    break;
                }
                if !regular_path(&path) {
                    self.incomplete = true;
                    continue;
                }
                let title = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                self.link(
                    scope,
                    RowKind::GeneratedType,
                    title,
                    path,
                    lsp::Range::default(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotation_processing_jdk_compatibility_uses_the_host_version() {
        assert_eq!(minimum_lombok(25), Some(40));
        assert_eq!(minimum_lombok(17), Some(22));
        let old = lombok_version("1.18.26").expect("stable release");
        assert!(minimum_lombok(25).is_some_and(|min| old < min));
        assert!(minimum_lombok(17).is_some_and(|min| old >= min));
        assert!(lombok_version("1.18.40-SNAPSHOT").is_none());
        assert!(minimum_lombok(99).is_none());
    }

    #[test]
    fn annotation_processing_keeps_maven_and_gradle_locations_without_raw_values() {
        let line = "[ERROR] /p/src/InvalidMapper.java:[19,5] No property named bad";
        assert_eq!(
            compiler_location(line),
            Some((
                Path::new("/p/src/InvalidMapper.java"),
                lsp::Position::new(18, 4)
            ))
        );
        let gradle = r"C:\src\CustomerService.java:27: error: cannot find symbol";
        assert_eq!(
            compiler_location(gradle),
            Some((
                Path::new(r"C:\src\CustomerService.java"),
                lsp::Position::new(26, 0)
            ))
        );
        for broken in [
            "Customer.java:0:",
            "/tmp/a.java:[0,3]",
            "/tmp/a.java:[1,0]",
            "text",
            "/tmp/a.java:99999999999999999999999:",
        ] {
            assert!(compiler_location(broken).is_none());
        }
    }
}
