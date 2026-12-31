use super::*;
use project::build_snapshot::BuildSnapshot;

pub(super) fn summary(model: &Structure) -> String {
    match model {
        Structure::Live(model) => format!(
            "Gradle {}  ·  {} {}",
            model.gradle_version,
            ui::t("Gradle JVM"),
            model.jvm_version
        ),
        Structure::Saved(_) => ui::t("Last sync · Read only").to_owned(),
    }
}

pub(super) fn saved_rows(snapshot: &BuildSnapshot) -> Vec<Row> {
    let mut rows = Vec::new();
    let modules = snapshot
        .modules
        .iter()
        .enumerate()
        .map(|(index, module)| (module.id.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    for (index, module) in snapshot.modules.iter().enumerate() {
        let directory = if module.directory.as_os_str().is_empty() {
            ui::t("Build root").to_owned()
        } else {
            module.directory.display().to_string()
        };
        let scope = if module.build == ":" {
            ui::t("Main build")
        } else {
            module.build.as_str()
        };
        let mut sets = BTreeMap::<&str, Vec<String>>::new();
        for source in &module.sources {
            let label = if source.resource {
                ui::t("Resources")
            } else {
                ui::t("Sources")
            };
            sets.entry(&source.name)
                .or_default()
                .push(format!("{label} · {}", source.directory.display()));
        }
        rows.push(Row {
            section: Section::Modules,
            module: Some(index),
            title: if module.id == ":" {
                module.name.clone()
            } else {
                module.id.clone()
            },
            subtitle: format!("{scope} · {directory}").into(),
            detail: format!(
                "{} · {scope}\n{} · {directory}\n{} · {}\n{} · {}",
                ui::t("Build root"),
                ui::t("Module directory"),
                ui::t("Source sets"),
                sets.len(),
                ui::t("Dependencies"),
                module.dependencies.len()
            )
            .into(),
            target: Some(Target::Module(index)),
            warning: false,
        });
        for (name, paths) in sets {
            rows.push(Row {
                section: Section::Sources,
                module: Some(index),
                title: name.to_owned(),
                subtitle: format!("{} · {directory}", module.id).into(),
                detail: paths.join("\n").into(),
                target: None,
                warning: false,
            });
        }
        for edge in &module.dependencies {
            let title = edge.selected.as_ref().unwrap_or(&edge.requested);
            let kind = if edge.depth == Some(0) {
                ui::t("Direct dependency")
            } else {
                ui::t("Transitive dependency")
            };
            rows.push(Row {
                section: Section::Dependencies,
                module: Some(index),
                title: title.clone(),
                subtitle: format!("{} · {}", module.id, edge.scope).into(),
                detail: format!(
                    "{kind} · {}\n{}\n{}",
                    edge.scope,
                    module.id,
                    if &edge.requested == title {
                        edge.requested.clone()
                    } else {
                        format!("{} → {title}", edge.requested)
                    }
                )
                .into(),
                // Following a substitution only changes the list filter.
                target: edge
                    .selected
                    .as_deref()
                    .and_then(|path| modules.get(path))
                    .copied()
                    .map(Target::Module),
                warning: edge.selected.is_none(),
            });
        }
    }
    rows.sort_by_key(|row| row.section);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use project::build_snapshot::{Dependency, Module, Source};

    #[test]
    fn saved_gradle_rows_can_filter_a_project_but_never_dispatch_a_task() {
        let module = |id: &str, build: &str| Module {
            name: id.into(),
            id: id.into(),
            build: build.into(),
            directory: id.replace(':', "_").into(),
            sources: vec![Source {
                name: "main".into(),
                test: false,
                resource: false,
                directory: "app/src/main/java".into(),
            }],
            dependencies: Vec::new(),
        };
        let mut app = module(":app", ":");
        app.dependencies.push(Dependency {
            requested: "org.example:core:1".into(),
            selected: Some(":south:core".into()),
            scope: "compileClasspath".into(),
            depth: Some(0),
        });
        let data = BuildSnapshot {
            imported: std::time::SystemTime::now(),
            modules: vec![
                module(":north:core", ":north"),
                app,
                module(":south:core", ":south"),
            ],
        };
        let rows = saved_rows(&data);
        assert!(
            rows.iter()
                .all(|row| matches!(row.target, None | Some(Target::Module(_))))
        );
        let dependency = rows
            .iter()
            .find(|row| row.matches("example:core:1"))
            .expect("Requested coordinate");
        assert!(dependency.section == Section::Dependencies && dependency.module == Some(1));
        assert!(dependency.target == Some(Target::Module(2)));
        assert!(
            rows.iter()
                .any(|row| row.section == Section::Sources && row.matches("src/main/java"))
        );
    }
}
