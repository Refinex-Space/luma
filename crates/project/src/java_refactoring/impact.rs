use super::{Change, JavaProjectSnapshot, PreviewFile, Project, WorktreeId};
use crate::{
    java_project::generated::Access,
    spring::beans::{Annotation, BeanIndex},
};
use gpui::App;
use language::SymbolKind;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

const BOOT: &str = "org.springframework.boot.autoconfigure.SpringBootApplication";
const COMPONENT_SCAN: &str = "org.springframework.context.annotation.ComponentScan";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Revision {
    sources: u64,
    spring: Option<(u64, (u64, u64, bool))>,
}

impl Revision {
    pub(super) fn capture(project: &Project, tree: WorktreeId) -> Self {
        Self {
            sources: project.java_source_revision(tree),
            spring: project
                .spring_project(tree)
                .map(|slot| (slot.revision, slot.context_generation())),
        }
    }
}

pub(super) struct Inputs {
    pub revision: Revision,
    access: Access,
    modules: BTreeSet<String>,
    index: Option<Arc<BeanIndex>>,
    incomplete: bool,
}

impl Inputs {
    pub(super) fn capture(
        project: &Project,
        tree: WorktreeId,
        changes: &[Change],
        cx: &App,
    ) -> Option<Self> {
        let spring = project.spring_project(tree);
        let modules = changes
            .iter()
            .flat_map(|change| change.old_path.iter().chain(&change.new_path))
            .filter_map(|path| spring?.module(path).map(|module| module.name.clone()))
            .collect();
        let index = spring
            .filter(|slot| !slot.has_unsaved_changes(cx) && slot.pending_modules.is_empty())
            .and_then(|slot| slot.index.clone());
        let incomplete = index.as_ref().is_none_or(|index| index.omitted > 0)
            || spring.is_some_and(|slot| slot.status != crate::spring::SpringStatus::Ready);
        Some(Self {
            revision: Revision::capture(project, tree),
            access: Access::new(project, tree, cx)?,
            modules,
            index,
            incomplete,
        })
    }

    pub(super) fn analyze(
        &self,
        root: &Path,
        model: Option<&JavaProjectSnapshot>,
        changes: &[Change],
        files: &mut [PreviewFile],
    ) -> (Vec<String>, Vec<String>) {
        let mut warnings = BTreeSet::new();
        let mut changed = BTreeSet::new();
        let mut production = BTreeSet::new();
        let mut by_path = BTreeMap::new();
        for (index, change) in changes.iter().enumerate() {
            for path in change.old_path.iter().chain(&change.new_path) {
                by_path.insert(path.as_path(), index);
                let Some((module, source)) = model.and_then(|model| model.source_ownership(path))
                else {
                    warnings.insert(
                        i18n::t(
                            "Some module owners are unknown. Check dependent modules manually.",
                        )
                        .to_string(),
                    );
                    continue;
                };
                changed.insert(module.directory.clone());
                if !source.is_some_and(|source| source.test) {
                    production.insert(module.directory.clone());
                }
            }
        }
        let dependents = model.map_or_else(Vec::new, |model| {
            let affected = model.graph().affected(&production);
            let mut visible = Vec::new();
            for path in &affected {
                let Some(module) = model.module(path) else {
                    continue;
                };
                if path != root && !self.access.allows(path) {
                    warnings.insert(
                        i18n::t("Some dependent modules are outside the visible scope.")
                            .to_string(),
                    );
                    continue;
                }
                if !model.unresolved_dependencies(path).is_empty() || module.unresolved_entries > 0
                {
                    warnings.insert(
                        i18n::t(
                            "The imported classpath is incomplete. Additional callers may exist.",
                        )
                        .to_string(),
                    );
                }
                visible.push((path.as_path(), module.name.as_deref()));
            }
            module_labels(visible, &changed, root)
        });
        let mut scans = Vec::new();
        let mut components = BTreeSet::new();
        for (position, change) in changes.iter().enumerate() {
            let Some(path) = change
                .old_path
                .as_deref()
                .filter(|p| p.extension().is_some_and(|ext| ext == "java"))
            else {
                continue;
            };
            for (annotation, arguments) in language::java_annotation_names(&change.before) {
                if matches!(
                    annotation.as_str(),
                    "org.springframework.stereotype.Service"
                        | "org.springframework.stereotype.Component"
                        | "org.springframework.stereotype.Repository"
                        | "org.springframework.stereotype.Controller"
                        | "org.springframework.web.bind.annotation.RestController"
                        | "org.springframework.boot.context.properties.ConfigurationProperties"
                        | "org.springframework.context.annotation.Configuration"
                        | BOOT
                ) {
                    components.insert(position);
                }
                // Nested test configurations can own narrower scans than the application.
                if !arguments
                    && matches!(annotation.as_str(), BOOT | COMPONENT_SCAN)
                    && let Some(shape) = Shape::read(path, &change.before)
                    && !shape.package.is_empty()
                {
                    scans.push((path, vec![shape.package]));
                }
            }
        }
        if self.incomplete && (!self.modules.is_empty() || !components.is_empty()) {
            warnings.insert(i18n::t("Spring analysis is incomplete. Verify component scanning and constructor injection.").to_string());
        }
        if let Some(index) = &self.index {
            for module in &self.modules {
                for property in index.properties_for_scope(module, true) {
                    if let Some(file) = by_path
                        .get(property.location.path.as_path())
                        .and_then(|position| files.get_mut(*position))
                    {
                        file.risks.push(format!(
                            "Spring · {} · {} ({})",
                            property.module, property.name, property.ty
                        ));
                    }
                }
            }
            for bean in &index.beans {
                if bean.boot && self.access.allows(&bean.location.path) {
                    scans.push((&bean.location.path, packages(&bean.ty, &bean.annotations)));
                }
                let Some(&position) = by_path.get(bean.location.path.as_path()) else {
                    continue;
                };
                let Some(file) = files.get_mut(position) else {
                    continue;
                };
                file.risks.push(format!(
                    "Spring · {} · {} · {}",
                    bean.module, bean.name, bean.ty
                ));
                for (consumer, injection) in index.usages(bean) {
                    let path = &injection.location.path;
                    if self.access.allows(path)
                        && let Ok(relative) = path.strip_prefix(root)
                    {
                        file.risks.push(format!(
                            "{} → {} · {}:{}",
                            consumer.name,
                            bean.name,
                            relative.display(),
                            injection.location.range.start.line.saturating_add(1)
                        ));
                    }
                }
                if !bean.factory {
                    components.insert(position);
                }
            }
        }
        for position in components {
            let (Some(change), Some(file)) = (changes.get(position), files.get_mut(position))
            else {
                continue;
            };
            let Some(path) = change.old_path.as_deref() else {
                continue;
            };
            let affected = model.and_then(|model| {
                let directory = &model.source_ownership(path)?.0.directory;
                Some(model.graph().affected(&BTreeSet::from([directory.clone()])))
            });
            let contexts = scans
                .iter()
                .filter_map(|(path, packages)| {
                    let module = model
                        .and_then(|model| model.source_ownership(path))
                        .map(|(owner, _)| &owner.directory);
                    if let (Some(affected), Some(module)) = (&affected, module)
                        && !affected.contains(module)
                    {
                        return None;
                    }
                    Some((path.strip_prefix(root).ok()?, packages.as_slice()))
                })
                .collect::<Vec<_>>();
            file.risks.extend(bean_risks(change, &contexts));
        }
        for file in files {
            let mut seen = BTreeSet::new();
            file.risks.retain(|risk| seen.insert(risk.clone()));
        }
        (dependents, warnings.into_iter().collect())
    }
}

fn module_labels<'a>(
    modules: impl IntoIterator<Item = (&'a Path, Option<&'a str>)>,
    changed: &BTreeSet<PathBuf>,
    root: &Path,
) -> Vec<String> {
    modules
        .into_iter()
        .filter_map(|(path, name)| {
            if changed.contains(path) {
                return None;
            }
            let relative = path.strip_prefix(root).ok()?.to_string_lossy();
            let relative = if relative.is_empty() { "." } else { &relative };
            Some(match name {
                Some(label) if label != relative => format!("{label} · {relative}"),
                _ => relative.to_owned(),
            })
        })
        .collect()
}

fn packages(ty: &str, annotations: &[Annotation]) -> Vec<String> {
    let mut result = BTreeSet::new();
    for annotation in annotations
        .iter()
        .filter(|annotation| matches!(annotation.ty.as_str(), BOOT | COMPONENT_SCAN))
    {
        let mut explicit = false;
        for key in [
            "scanBasePackages",
            "basePackages",
            "value",
            "basePackageClasses",
            "scanBasePackageClasses",
        ] {
            for attribute in annotation.attributes.get(key).into_iter().flatten() {
                explicit = true;
                let mut package = attribute.name.trim_matches('"');
                if key.ends_with("Classes") {
                    let Some((prefix, _)) = package.trim_end_matches(".class").rsplit_once('.')
                    else {
                        continue;
                    };
                    package = prefix;
                }
                if package.split('.').all(|part| {
                    !part.is_empty() && part.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
                }) {
                    result.insert(package.to_owned());
                }
            }
        }
        if !explicit
            && !annotation.meta
            && let Some((package, _)) = ty.rsplit_once('.')
        {
            result.insert(package.to_owned());
        }
    }
    result.into_iter().collect()
}

fn leaves_scan(old: &str, new: &str, roots: &[String]) -> bool {
    let covered = |package: &str| {
        roots.iter().any(|root| {
            package == root
                || package
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    };
    covered(old) && !covered(new)
}

struct Shape {
    package: String,
    constructors: BTreeSet<Vec<String>>,
}

impl Shape {
    fn read(path: &Path, source: &str) -> Option<Self> {
        let source = source.replace("\r\n", "\n").replace('\r', "\n");
        let name = path.file_stem()?.to_str()?;
        let declarations = language::declarations(&source, None, path).ok()?;
        let mut classes = declarations
            .iter()
            .filter(|item| item.kind == SymbolKind::Class && item.name == name);
        let class = classes.next()?;
        if classes.next().is_some() {
            return None;
        }
        let package = class.container.replace("::", ".");
        let mut constructors = BTreeSet::new();
        for declaration in declarations
            .iter()
            .filter(|item| item.kind == SymbolKind::Constructor && item.name == name)
        {
            constructors.insert(declaration.java_constructor_parameters(&source)?);
        }
        if constructors.is_empty() {
            constructors.insert(Vec::new());
        }
        Some(Self {
            package,
            constructors,
        })
    }

    fn added_inputs(&self, previous: &Self) -> Vec<String> {
        let mut added = BTreeSet::new();
        for params in self.constructors.difference(&previous.constructors) {
            let mut counts = BTreeMap::new();
            for ty in params {
                let count = counts.entry(ty).or_insert(0usize);
                *count += 1;
                if !previous
                    .constructors
                    .iter()
                    .any(|old| old.iter().filter(|entry| *entry == ty).count() >= *count)
                {
                    added.insert(ty.clone());
                }
            }
        }
        added.into_iter().collect()
    }
}

pub(super) fn bean_risks(change: &Change, contexts: &[(&Path, &[String])]) -> Vec<String> {
    let before = change
        .old_path
        .as_deref()
        .and_then(|path| Shape::read(path, &change.before));
    let after = change
        .new_path
        .as_deref()
        .and_then(|path| Shape::read(path, &change.after));
    let (Some(before), Some(after)) = (before, after) else {
        return vec![
            i18n::t("Cannot verify this bean after the edit. Check its injection points.")
                .to_string(),
        ];
    };
    let mut risks = Vec::new();
    if before.package != after.package {
        for (source, roots) in contexts {
            if leaves_scan(&before.package, &after.package, roots) {
                risks.push(format!(
                    "{} · {} → {} · {}",
                    i18n::t("Bean moves outside the known component scan"),
                    before.package,
                    after.package,
                    source.display()
                ));
            }
        }
        if contexts.iter().all(|(_, roots)| roots.is_empty()) {
            risks.push(
                i18n::t("Component scan scope unknown. Check the destination package.").to_string(),
            );
        }
    }
    if before.constructors != after.constructors {
        let added = after.added_inputs(&before);
        risks.push(if added.is_empty() {
            i18n::t("Constructor signature changed. Check Spring injection.").to_string()
        } else {
            format!(
                "{} · {}",
                i18n::t("Check new constructor dependencies"),
                added.join(", ")
            )
        });
    }
    risks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spring::beans::Annotation;

    #[test]
    fn production_changes_require_review_of_only_the_affected_module_set() {
        let root = Path::new("/workspace");
        let selected = BTreeSet::from([root.join("policy")]);
        let paths = [
            root.join("policy"),
            root.join("shop"),
            root.join("shop/client"),
        ];
        let names = module_labels(
            paths.iter().map(|path| (path.as_path(), Some("orders"))),
            &selected,
            root,
        );
        assert_eq!(names, ["orders · shop", "orders · shop/client"]);
    }

    #[test]
    fn spring_scan_detects_component_leaving_the_explicit_package() {
        let annotation: Annotation = serde_json::from_value(serde_json::json!({
            "annotationType": BOOT,
            "attributes":{"scanBasePackages":[{"name":"com.example.multimodule"}]}
        }))
        .expect("Spring Tools annotation");
        let scopes = packages("com.example.multimodule.application.App", &[annotation]);
        assert_eq!(scopes, ["com.example.multimodule"]);
        assert!(leaves_scan(
            "com.example.multimodule.service",
            "com.example",
            &scopes
        ));
        assert!(leaves_scan(
            "com.example.multimodule",
            "com.example.multimodule2",
            &scopes
        ));
        assert!(!leaves_scan(
            "com.example.multimodule.service",
            "com.example.multimodule.sub",
            &scopes
        ));
        assert!(!leaves_scan("org.unknown", "org.other", &scopes));
    }

    #[test]
    fn spring_constructor_dependencies_compare_signatures_and_not_parameter_names() {
        let path = Path::new("MyService.java");
        let initial = Shape::read(
            path,
            "class MyService { MyService(ServiceProperties p) {} }",
        )
        .expect("initial");
        let added = Shape::read(
            path,
            "class MyService { MyService(ServiceProperties p, boolean verbose) {} }",
        )
        .expect("added");
        let renamed = Shape::read(
            path,
            "class MyService { MyService(ServiceProperties settings) {} }",
        )
        .expect("rename");
        assert_eq!(added.added_inputs(&initial), ["boolean"]);
        assert!(renamed.added_inputs(&initial).is_empty());
        let file = Path::new("ServiceProperties.java");
        let implicit =
            Shape::read(file, "class ServiceProperties { String message; }").expect("properties");
        let explicit = Shape::read(
            file,
            "class ServiceProperties { public ServiceProperties(String message) {} }",
        )
        .expect("constructor");
        assert_eq!(explicit.added_inputs(&implicit), ["String"]);
        let empty = Shape::read(
            file,
            "class ServiceProperties { public ServiceProperties(){} }",
        )
        .expect("default");
        assert_eq!(empty.constructors, implicit.constructors);
    }
}
