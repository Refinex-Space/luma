use super::{Classpath, catalog};
use crate::{
    java_project::{
        JavaModule, JavaPathKind, JavaProjectKind, JavaProjectSnapshot, JavaSourceRoot, binary,
    },
    maven::archive,
};
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};
use util::paths::SanitizedPath;

pub(super) async fn verify(
    snapshot: &JavaProjectSnapshot,
    roots: &[PathBuf],
    module: &Path,
    source: &Path,
    main: &str,
    paths: &Classpath,
) -> Result<(Vec<PathBuf>, PathBuf)> {
    let (owner, root, output) = production(snapshot, source)
        .context("No unique production source root and output for the Java main class")?;
    let package = main.rsplit_once('.').map_or("", |(package, _)| package);
    ensure!(
        owner.directory == module
            && source
                .extension()
                .is_some_and(|extension| extension == "java")
            && catalog::class_name(main)
            && source
                .parent()
                .and_then(|directory| snapshot.package_for_directory(directory))
                .as_deref()
                == Some(package),
        "Main class does not belong to the selected Java module and package"
    );
    let modular = paths.modulepaths.contains(output);
    ensure!(
        modular || paths.classpaths.contains(output),
        "The selected Java module's production output is missing from the runtime paths"
    );
    let candidates = source_paths(snapshot, owner, root, paths);
    crate::spring::validate_boot_paths(
        &snapshot.root,
        roots,
        paths
            .classpaths
            .iter()
            .chain(&paths.modulepaths)
            .chain(candidates.iter().map(|(path, _)| *path)),
    )
    .context("Java runtime or source path crosses a worktree boundary")?;

    let internal = main.replace('.', "/");
    let entry = format!("{internal}.class");
    if modular {
        let descriptor = output.join("module-info.class");
        ensure!(
            descriptor.is_file() && direct(&snapshot.root, &descriptor),
            "Missing or linked module-info.class in the selected Java output"
        );
    } else {
        check_preceding_entries(&paths.classpaths, output, &entry).await?;
    }
    let sources = candidates
        .into_iter()
        .filter(|(source, output)| {
            source.is_dir()
                && output.is_dir()
                && direct(&snapshot.root, source)
                && direct(&snapshot.root, output)
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let class = output.join(&entry);
    ensure!(
        sources.first() == Some(&root.path)
            && owns_output(snapshot, module, &class)
            && direct(&snapshot.root, source)
            && direct(&snapshot.root, &class)
            && class.is_file(),
        "Missing, linked or ambiguous Java main class. Rebuild the selected module"
    );
    let mut bytes = Vec::new();
    File::open(&class)?
        .take(binary::MAX_CLASS as u64 + 1)
        .read_to_end(&mut bytes)?;
    binary::verify_name(&bytes, &internal)
        .context("Compiled main class does not match the selected Java application")?;
    Ok((sources, output.clone()))
}

fn direct(worktree: &Path, path: &Path) -> bool {
    let Ok(resolved) = path.canonicalize() else {
        return false;
    };
    let resolved = SanitizedPath::new(&resolved).as_path();
    if resolved == path {
        return true;
    }
    // A worktree itself may use a system alias, for example /tmp on macOS.
    path.strip_prefix(worktree).is_ok_and(|relative| {
        worktree
            .canonicalize()
            .is_ok_and(|root| SanitizedPath::new(&root).join(relative) == resolved)
    })
}

fn owns_output(snapshot: &JavaProjectSnapshot, module: &Path, path: &Path) -> bool {
    let mut found = false;
    for entry in snapshot.owners(path) {
        match entry.kind {
            JavaPathKind::Classes if entry.module == module => found = true,
            JavaPathKind::Library => {}
            _ => return false,
        }
    }
    found
}

fn production<'a>(
    snapshot: &'a JavaProjectSnapshot,
    path: &Path,
) -> Option<(&'a JavaModule, &'a JavaSourceRoot, &'a PathBuf)> {
    let (module, root) = snapshot.source_ownership(path)?;
    let root = root?;
    let output = root.output.as_ref().or(module.output.as_ref())?;
    // The owner index merges repeated JDT entries, even when their outputs disagree.
    if module.kind == JavaProjectKind::Container
        || !module.directory.starts_with(&snapshot.root)
        || !root.path.starts_with(&module.directory)
        || root.test
        || root.generated.is_some()
        || !matches!(root.source_set.as_deref(), None | Some("main"))
        || !owns_output(snapshot, &module.directory, output)
        || module.roots.iter().any(|other| {
            other.path == root.path
                && other.output.as_ref().or(module.output.as_ref()) != Some(output)
        })
    {
        return None;
    }
    Some((module, root, output))
}

fn source_paths<'a>(
    snapshot: &'a JavaProjectSnapshot,
    selected: &'a JavaModule,
    main: &JavaSourceRoot,
    paths: &Classpath,
) -> Vec<(&'a PathBuf, &'a PathBuf)> {
    let mut order = HashMap::new();
    for (index, path) in paths
        .classpaths
        .iter()
        .chain(&paths.modulepaths)
        .enumerate()
    {
        order.entry(path).or_insert(index);
    }
    let mut pending = vec![selected];
    let mut visited = HashSet::new();
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    while let Some(module) = pending.pop() {
        if !visited.insert(&module.directory) {
            continue;
        }
        for root in &module.roots {
            if let Some((owner, root, output)) = production(snapshot, &root.path)
                && owner.directory == module.directory
                && let Some(index) = order.get(output)
                && seen.insert(&root.path)
            {
                let rank = (
                    module.directory != selected.directory,
                    root.path != main.path,
                    *index,
                );
                sources.push((rank, (&root.path, output)));
            }
        }
        // The graph resolves unique JDT names but does not retain the scope of each edge.
        for path in snapshot
            .graph()
            .dependencies(&module.directory)
            .into_iter()
            .flatten()
        {
            if let Some(dependency) = snapshot.module(path)
                && module.dependencies.iter().any(|reference| {
                    Some(&reference.project) == dependency.name.as_ref()
                        && !reference.test
                        && matches!(
                            reference.scope.as_deref(),
                            None | Some(
                                "compile"
                                    | "runtime"
                                    | "main"
                                    | "api"
                                    | "implementation"
                                    | "runtimeOnly"
                            )
                        )
                })
            {
                pending.push(dependency);
            }
        }
    }
    sources.sort_by_key(|(rank, _)| *rank);
    sources.into_iter().map(|(_, paths)| paths).collect()
}

async fn check_preceding_entries(paths: &[PathBuf], output: &Path, entry: &str) -> Result<()> {
    let mut seen = HashSet::new();
    let mut archives = 0;
    for path in paths.iter().take_while(|path| *path != output) {
        if !seen.insert(path) {
            continue;
        }
        ensure!(
            !path.ends_with("*"),
            "A wildcard precedes the Java application output. Put the selected module first"
        );
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let shadowed = if metadata.is_dir() {
            path.join(entry).try_exists()?
        } else {
            archives += 1;
            ensure!(
                metadata.is_file() && archives <= 128,
                "Cannot verify the Java classpath. Put the selected module first"
            );
            archive_contains(path, entry)
                .await
                .context("Cannot verify an earlier Java archive. Put the selected module first")?
        };
        ensure!(
            !shadowed,
            "An earlier classpath entry shadows the Java main class. Put the selected module first"
        );
    }
    Ok(())
}

async fn archive_contains(path: &Path, entry: &str) -> Result<bool> {
    let mut file = File::open(path)?;
    let (index, offset) = archive::jar_index(&mut file).await?;
    let mut manifest = None;
    let mut versioned = false;
    for item in index.file().entries() {
        let name = item.filename().as_str()?;
        if name == entry {
            return Ok(true);
        }
        if name.eq_ignore_ascii_case("META-INF/MANIFEST.MF") {
            ensure!(manifest.replace(name).is_none(), "Duplicate JAR manifest");
        }
        ensure!(name != "META-INF/INDEX.LIST", "Indirect Java archive index");
        if let Some((version, binary)) = name
            .strip_prefix("META-INF/versions/")
            .and_then(|path| path.split_once('/'))
            && binary == entry
            && version.parse::<u32>().is_ok_and(|version| version >= 9)
        {
            versioned = true;
        }
    }
    let Some(manifest) = manifest else {
        return Ok(false);
    };
    let bytes = archive::read_checked_bytes(file, &index, offset, manifest, 128 * 1024).await?;
    // Class-Path can prepend additional archives that were never part of JDT's
    // runtime response. Only the main manifest section affects class loading.
    let headers = std::str::from_utf8(&bytes)?
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace("\n ", "");
    for line in headers.lines().take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        ensure!(
            !name.eq_ignore_ascii_case("Class-Path") || value.trim().is_empty(),
            "Indirect Java archive classpath"
        );
        if versioned
            && name.eq_ignore_ascii_case("Multi-Release")
            && value.trim().eq_ignore_ascii_case("true")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_project::{
        JavaModuleReference, JavaOrigin, JavaRootKind,
        binary::{test_class, test_module},
    };
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use std::{fs, sync::Arc};

    fn module(root: &Path, name: &str) -> Result<JavaModule> {
        let directory = root.join(name);
        let source = directory.join("src/main/java");
        let output = directory.join("bin/main");
        fs::create_dir_all(source.join("p"))?;
        fs::create_dir_all(output.join("p"))?;
        Ok(JavaModule {
            name: Some(name.to_owned()),
            kind: JavaProjectKind::Gradle,
            roots: vec![JavaSourceRoot {
                path: source,
                kind: JavaRootKind::Source,
                kind_origin: JavaOrigin::Build,
                test: false,
                source_set: Some("main".into()),
                generated: None,
                output: Some(output),
            }],
            output: Some(directory.join("bin/default")),
            directory,
            dependencies: Vec::new(),
            libraries: Vec::new(),
            compiler: Default::default(),
            unresolved_entries: 0,
        })
    }

    fn dependency(project: &str, scope: &str) -> JavaModuleReference {
        JavaModuleReference {
            project: project.to_owned(),
            scope: Some(scope.to_owned()),
            test: false,
            without_test_code: true,
        }
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        root: PathBuf,
        worktrees: Vec<PathBuf>,
        app: JavaModule,
        others: Vec<JavaModule>,
        output: PathBuf,
        paths: Classpath,
        source: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temporary = tempfile::tempdir()?;
            let root = SanitizedPath::new(&temporary.path().canonicalize()?).join("worktree");
            let app = module(&root, "app")?;
            let source = app.directory.join("src/main/java/p/App.java");
            fs::File::create(&source)?;
            let output = app.directory.join("bin/main");
            fs::write(output.join("p/App.class"), test_class("p/App"))?;
            let paths = Classpath {
                project_root: lsp::Uri::from_file_path(&app.directory)
                    .ok()
                    .context("URI")?,
                classpaths: vec![output.clone()],
                modulepaths: Vec::new(),
            };
            Ok(Self {
                _temporary: temporary,
                worktrees: vec![root.clone()],
                root,
                app,
                others: Vec::new(),
                output,
                paths,
                source,
            })
        }

        fn check(&self) -> Result<(Vec<PathBuf>, PathBuf)> {
            let modules = std::iter::once(&self.app)
                .chain(&self.others)
                .map(|module| (module.directory.clone(), Arc::new(module.clone())))
                .collect();
            let snapshot = JavaProjectSnapshot::index(1, self.root.as_path().into(), None, modules);
            self.paths.validate(&self.app.directory, &self.source)?;
            smol::block_on(verify(
                &snapshot,
                &self.worktrees,
                &self.app.directory,
                &self.source,
                "p.App",
                &self.paths,
            ))
        }
    }

    #[test]
    fn earlier_class_wins_even_when_the_selected_output_is_present() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let other = module(&fixture.root, "other")?;
        let earlier = other.directory.join("bin/main");
        fs::write(earlier.join("p/App.class"), test_class("p/App"))?;
        fixture.others.push(other);
        fixture.paths.classpaths.insert(0, earlier);
        assert!(fixture.check().is_err());
        fixture.paths.classpaths.swap(0, 1);
        fixture.paths.classpaths.push(fixture.output.clone());
        fixture
            .paths
            .classpaths
            .insert(0, fixture.root.join("resources"));
        assert_eq!(
            fixture.check()?,
            (
                vec![fixture.app.directory.join("src/main/java")],
                fixture.output
            )
        );
        Ok(())
    }

    #[test]
    fn missing_mismatched_and_unselected_outputs_do_not_fall_back() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let fallback = fixture.app.directory.join("bin/default");
        fs::create_dir_all(fallback.join("p"))?;
        fs::write(fallback.join("p/App.class"), test_class("p/App"))?;
        fixture.paths.classpaths = vec![fallback.clone()];
        assert!(fixture.check().is_err());
        fixture.paths.classpaths.insert(0, fixture.output.clone());
        let class = fixture.output.join("p/App.class");
        fs::write(&class, test_class("q/App"))?;
        assert!(fixture.check().is_err());
        fs::remove_file(class)?;
        assert!(fixture.check().is_err());
        fixture.app.roots[0].output = None;
        assert_eq!(fixture.check()?.1, fallback);
        fixture.app.output = None;
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[test]
    fn a_plain_project_can_use_its_imported_external_output() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let external = fixture.root.with_file_name("jdt-workspace").join("app/bin");
        fs::create_dir_all(external.join("p"))?;
        fs::write(external.join("p/App.class"), test_class("p/App"))?;
        fixture.app.kind = JavaProjectKind::Plain;
        fixture.app.roots[0].source_set = None;
        fixture.app.roots[0].output = None;
        fixture.app.output = Some(external.clone());
        fixture.paths.classpaths = vec![external.clone()];
        assert_eq!(fixture.check()?.1, external);
        fixture.worktrees.push(external);
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[test]
    fn a_named_module_requires_a_descriptor_and_uses_its_own_output() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let earlier = fixture.root.join("library");
        fs::create_dir_all(earlier.join("p"))?;
        fs::write(earlier.join("p/App.class"), test_class("p/App"))?;
        fixture.paths.classpaths = vec![earlier];
        fixture.paths.modulepaths.push(fixture.output.clone());
        assert!(fixture.check().is_err());
        fs::write(
            fixture.output.join("module-info.class"),
            test_module("org.example.app"),
        )?;
        assert_eq!(fixture.check()?.1, fixture.output);
        Ok(())
    }

    #[test]
    fn sources_follow_production_dependencies_in_runtime_order_only() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.app.dependencies = vec![
            dependency("library", "compile"),
            dependency("other", "test"),
            dependency("absent", "runtime"),
            dependency("ambiguous", "main"),
        ];
        let mut library = module(&fixture.root, "library")?;
        library.dependencies.push(dependency("common", "runtime"));
        let mut test = library.roots[0].clone();
        test.path = library.directory.join("src/test/java");
        test.test = true;
        fs::create_dir_all(&test.path)?;
        library.roots.push(test);
        let mut duplicate = module(&fixture.root, "duplicate")?;
        duplicate.name = Some("ambiguous".to_owned());
        fixture.others = vec![
            library,
            module(&fixture.root, "common")?,
            module(&fixture.root, "other")?,
            module(&fixture.root, "absent")?,
            module(&fixture.root, "ambiguous")?,
            duplicate,
        ];
        for name in ["other", "common", "ambiguous", "library", "duplicate"] {
            fixture
                .paths
                .classpaths
                .push(fixture.root.join(name).join("bin/main"));
        }
        assert_eq!(
            fixture.check()?.0,
            ["app", "common", "library"].map(|name| fixture.root.join(name).join("src/main/java"))
        );
        Ok(())
    }

    #[test]
    fn conflicting_source_or_output_ownership_is_not_a_launch_target() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut duplicate = fixture.app.roots[0].clone();
        duplicate.output = fixture.app.output.clone();
        fixture.app.roots.push(duplicate);
        assert!(fixture.check().is_err());
        fixture.app.roots.truncate(1);
        fixture.app.roots[0].kind = JavaRootKind::Unknown;
        assert!(fixture.check().is_err());
        fixture.app.roots[0].kind = JavaRootKind::Source;
        fixture.app.roots[0].test = true;
        assert!(fixture.check().is_err());
        fixture.app.roots[0].test = false;
        let mut other = module(&fixture.root, "other")?;
        other.output = Some(fixture.output.clone());
        fixture.others.push(other);
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[test]
    fn a_main_class_cannot_use_a_source_in_another_package() -> Result<()> {
        let mut fixture = Fixture::new()?;
        fixture.source = fixture.app.directory.join("src/main/java/App.java");
        fs::File::create(&fixture.source)?;
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[test]
    fn another_worktree_cannot_supply_a_runtime_or_source_path() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let nested = fixture.root.join("nested");
        fs::create_dir(&nested)?;
        fixture.worktrees.push(nested.clone());
        fixture.paths.classpaths.push(nested.join("library.jar"));
        assert!(fixture.check().is_err());
        fixture.paths.classpaths.truncate(1);
        fixture.worktrees.push(fixture.app.directory.join("src"));
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_modules_class_cannot_impersonate_the_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let other = fixture.root.join("other.class");
        fs::write(&other, test_class("p/App"))?;
        let class = fixture.output.join("p/App.class");
        fs::remove_file(&class)?;
        std::os::unix::fs::symlink(other, class)?;
        assert!(fixture.check().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_dependency_cannot_claim_sources_for_a_link_to_another_output() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut library = module(&fixture.root, "library")?;
        let alias = library.directory.join("linked");
        std::os::unix::fs::symlink(&fixture.output, &alias)?;
        library.roots[0].output = Some(alias.clone());
        fixture
            .app
            .dependencies
            .push(dependency("library", "compile"));
        fixture.others.push(library);
        fixture.paths.classpaths.push(alias);
        assert_eq!(
            fixture.check()?.0,
            [fixture.app.directory.join("src/main/java")]
        );
        Ok(())
    }

    fn jar(path: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
        smol::block_on(async {
            let mut writer = ZipFileWriter::new(Vec::new());
            for &(name, bytes) in entries {
                writer
                    .write_entry_whole(
                        ZipEntryBuilder::new(name.into(), Compression::Deflate),
                        bytes,
                    )
                    .await?;
            }
            fs::write(path, writer.close().await?)?;
            Ok(())
        })
    }

    #[test]
    fn only_archives_preceding_the_output_can_shadow_the_main() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let archive = fixture.root.join("library.jar");
        fixture.paths.classpaths.insert(0, archive.clone());
        jar(&archive, &[("q/App.class", b"other")])?;
        assert_eq!(fixture.check()?.1, fixture.output);
        jar(&archive, &[("p/App.class", b"earlier")])?;
        assert!(fixture.check().is_err());
        jar(
            &archive,
            &[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: other.jar\r\n\r\n",
            )],
        )?;
        assert!(fixture.check().is_err());
        jar(
            &archive,
            &[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n\r\n",
                ),
                ("META-INF/versions/17/p/App.class", b"earlier"),
            ],
        )?;
        assert!(fixture.check().is_err());
        fixture.paths.classpaths.swap(0, 1);
        assert_eq!(fixture.check()?.1, fixture.output);
        Ok(())
    }
}
