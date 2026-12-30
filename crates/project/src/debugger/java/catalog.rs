use super::*;
use crate::java_project::parse_java_uri;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainClass {
    pub module: String,
    pub main_class: String,
    pub path: PathBuf,
}

impl MainClass {
    pub fn application(&self, snapshot: &JavaProjectSnapshot) -> Result<DebugScenario> {
        let Some((owner, Some(root))) = snapshot.source_ownership(&self.path) else {
            anyhow::bail!(i18n::t("Main class not found in the selected module."));
        };
        ensure!(
            owner.name.as_deref() == Some(self.module.as_str())
                && !root.test
                && root.generated.is_none(),
            "{}",
            i18n::t("Main class not found in the selected module.")
        );
        let relative = owner.directory.strip_prefix(&snapshot.root)?;
        let directory = if relative.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            relative
                .to_str()
                .context("Invalid Java module path")?
                .replace(std::path::MAIN_SEPARATOR, "/")
        };
        Ok(scenario(
            format!("{} · {}", self.module, self.main_class),
            json!({"request":"launch","projectName":self.module,
                "moduleDirectory":directory,"mainClass":self.main_class}),
        ))
    }
}

impl Project {
    pub fn java_main_in_file(
        &self,
        tree: WorktreeId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<DebugScenario>>> {
        let binding = Binding::for_launch(self, tree, false, cx);
        cx.spawn(async move |_, cx| {
            let binding = binding?;
            let Some((owner, Some(root))) = binding.snapshot.source_ownership(&path) else {
                return Ok(None);
            };
            let Some(name) = owner.name.as_deref() else {
                return Ok(None);
            };
            ensure!(
                !root.test && root.generated.is_none(),
                "Choose a production Java source file"
            );
            binding.source(name, &path, false, cx)?;
            let tools = binding.project.read_with(cx, |project, cx| {
                project
                    .lsp_store()
                    .read(cx)
                    .java_debug_tools_loaded(binding.id)
            })?;
            let entries = if tools {
                binding
                    .mains(cx)
                    .await?
                    .into_iter()
                    .filter(|entry| entry.module == name && entry.path == path)
                    .collect::<Vec<_>>()
            } else {
                let server = binding.server(cx)?;
                let methods = crate::java_project::entry::main_methods(&server, &path).await?;
                binding.server(cx)?;
                let package = path
                    .parent()
                    .and_then(|parent| binding.snapshot.package_for_directory(parent))
                    .context("No Java source package")?;
                methods
                    .into_iter()
                    .map(|method| MainClass {
                        module: name.to_owned(),
                        main_class: qualified_name(&package, method.class),
                        path: path.clone(),
                    })
                    .collect()
            };
            match entries.as_slice() {
                [main] => main.application(&binding.snapshot).map(Some),
                _ => Ok(None),
            }
        })
    }
}

fn qualified_name(package: &str, class: String) -> String {
    if package.is_empty() {
        class
    } else {
        format!("{package}.{class}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestClass {
    pub module: String,
    pub class: String,
    pub path: PathBuf,
    pub line: u32,
    pub engine: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestMethod {
    pub name: String,
    pub line: u32,
}

#[derive(Clone)]
pub struct JavaCatalog {
    pub tree: WorktreeId,
    pub revision: u64,
    pub applications: Vec<MainClass>,
    pub classes: Vec<TestClass>,
    pub warnings: Vec<String>,
    pub(super) binding: Binding,
    complete: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    project_name: String,
    main_class: String,
    file_path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestItem {
    project_name: String,
    #[serde(default)]
    jdt_handler: String,
    full_name: String,
    test_level: u32,
    test_kind: u32,
    uri: Option<String>,
    range: Option<lsp::Range>,
    #[serde(default)]
    children: Vec<TestItem>,
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && !name.starts_with(|ch: char| ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

pub(super) fn class_name(value: &str) -> bool {
    value.len() <= 2048 && value.split('.').all(identifier)
}

fn uri(path: &Path) -> Result<String> {
    Ok(lsp::Uri::from_file_path(path)
        .ok()
        .context("Invalid Java source location")?
        .as_str()
        .to_owned())
}

impl TestItem {
    fn source(&self) -> Result<(PathBuf, u32)> {
        let path = self
            .uri
            .as_ref()
            .and_then(|raw| parse_java_uri(raw))
            .and_then(|uri| uri.to_file_path().ok())
            .context("Missing local test source")?;
        let range = self.range.context("Missing JDT test position")?;
        Ok((
            path,
            range
                .start
                .line
                .checked_add(1)
                .context("Invalid test range")?,
        ))
    }

    fn classes(&self, module: &str, result: &mut Vec<TestClass>) -> Result<()> {
        ensure!(
            self.project_name == module && matches!(self.test_level, 4..=6),
            "Unexpected test hierarchy"
        );
        if self.test_level == 5 {
            let (path, line) = self.source()?;
            let engine = match self.test_kind {
                0 => "JUnit 5",
                1 => "JUnit 4",
                2 => "TestNG",
                3 => "JUnit 6",
                _ => anyhow::bail!("Unknown Java test engine"),
            };
            ensure!(
                class_name(&self.full_name) && result.len() < 32768,
                "Unsupported Java test class"
            );
            result.push(TestClass {
                module: module.to_owned(),
                class: self.full_name.clone(),
                path,
                line,
                engine: engine.to_owned(),
            });
        }
        for child in &self.children {
            child.classes(module, result)?;
        }
        Ok(())
    }

    fn methods(&self, class: &TestClass, methods: &mut BTreeMap<String, u32>) -> Result<()> {
        if self.test_level == 5
            && self.full_name == class.class
            && self.project_name == class.module
        {
            ensure!(
                self.source()?.0 == class.path,
                "JDT returned tests from another source"
            );
            for child in &self.children {
                if child.test_level != 6 {
                    continue;
                }
                let (owner, name) = child
                    .full_name
                    .split_once('#')
                    .context("Missing JDT test selector")?;
                let name = name.split('(').next().context("Missing test method")?;
                let (path, line) = child.source()?;
                ensure!(
                    owner == class.class
                        && child.project_name == class.module
                        && path == class.path
                        && identifier(name),
                    "Unsupported Java test method"
                );
                // Surefire selects a method name, not a JDT overload signature.
                ensure!(
                    methods.insert(name.to_owned(), line).is_none(),
                    "Ambiguous overloaded test. Run the class instead"
                );
            }
        }
        for child in &self.children {
            child.methods(class, methods)?;
        }
        Ok(())
    }
}

impl Binding {
    async fn materialize_application_sources(
        &self,
        locations: BTreeSet<PathBuf>,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        let project = self.project.upgrade().context("Java project closed")?;
        let pending = cx.update(|cx| {
            crate::symbol_index::prepare_sources_for_tree(
                &project,
                Some(self.tree),
                move |_, root, relative| {
                    let directory = root.join(relative.as_std_path());
                    // Resolve metadata only below the selected production roots or
                    // along the ancestor chain to a specific saved configuration.
                    directory
                        .ancestors()
                        .any(|parent| locations.contains(parent))
                        || locations
                            .range(directory.clone()..)
                            .next()
                            .is_some_and(|path| path.starts_with(&directory))
                },
                cx,
            )
        });
        let complete = pending.await?;
        self.server(cx)?;
        Ok(complete)
    }

    pub(super) async fn application_entries(
        &self,
        requested: Option<&str>,
        directory: Option<&Path>,
        cx: &mut AsyncApp,
    ) -> Result<(Vec<MainClass>, bool)> {
        use futures::{StreamExt as _, stream};
        self.server(cx)?;
        let tools = self.project.read_with(cx, |project, cx| {
            project
                .lsp_store()
                .read(cx)
                .java_debug_tools_loaded(self.id)
        })?;
        if tools {
            let mut entries = self.mains(cx).await?;
            if let Some(directory) = directory {
                entries.retain(|entry| {
                    self.snapshot
                        .source_ownership(&entry.path)
                        .is_some_and(|(module, _)| module.directory == directory)
                });
            }
            if let Some(main) = requested {
                let locations = entries
                    .iter()
                    .filter(|entry| entry.main_class == main)
                    .map(|entry| entry.path.clone())
                    .collect::<BTreeSet<_>>();
                if !locations.is_empty() {
                    ensure!(
                        self.materialize_application_sources(locations, cx).await?,
                        "The Java source root is not fully available"
                    );
                }
            }
            return Ok((entries, false));
        }
        let requested_path = requested.map(|name| {
            let outer = name.split('$').next().unwrap_or(name);
            format!("{}.java", outer.replace('.', "/"))
        });
        let locations = self
            .snapshot
            .modules()
            .filter(|module| directory.is_none_or(|directory| directory == module.directory))
            .flat_map(|module| &module.roots)
            .filter(|root| {
                root.kind == crate::java_project::JavaRootKind::Source
                    && !root.test
                    && root.generated.is_none()
            })
            .map(|root| {
                requested_path
                    .as_ref()
                    .map_or_else(|| root.path.clone(), |name| root.path.join(name))
            })
            .collect::<BTreeSet<_>>();
        let loaded = self.materialize_application_sources(locations, cx).await?;
        let (paths, mut partial) = self.native_candidates(requested, directory, cx).await?;
        partial |= !loaded;
        ensure!(
            !partial || requested.is_none(),
            "{}",
            i18n::t("Java entry point scan incomplete. Check the source package and module.")
        );
        let java = self.server(cx)?;
        let mut eligible = Vec::new();
        for path in paths {
            let Some((owner, Some(root))) = self.snapshot.source_ownership(&path) else {
                continue;
            };
            let Some(name) = owner.name.as_deref() else {
                continue;
            };
            if root.test || root.generated.is_some() || self.source(name, &path, false, cx).is_err()
            {
                continue;
            }
            let Some(package) = path
                .parent()
                .and_then(|path| self.snapshot.package_for_directory(path))
            else {
                continue;
            };
            eligible.push((path, name, package));
        }
        let mut results = Vec::new();
        let mut requests = stream::iter(eligible)
            .map(|(path, name, package)| {
                let java = &java;
                async move {
                    let methods = crate::java_project::entry::main_methods(java, &path).await;
                    (path, name, package, methods)
                }
            })
            .buffer_unordered(4);
        while let Some((path, name, package, methods)) = requests.next().await {
            self.server(cx)?;
            let methods = match methods {
                Ok(methods) => methods,
                Err(_) if requested.is_none() => {
                    partial = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            for method in methods {
                let main_class = qualified_name(&package, method.class);
                if requested.is_none_or(|requested| requested == main_class)
                    && class_name(&main_class)
                {
                    results.push(MainClass {
                        module: name.to_owned(),
                        main_class,
                        path: path.clone(),
                    });
                }
            }
        }
        results.sort_by(|left, right| {
            (&left.module, &left.main_class).cmp(&(&right.module, &right.main_class))
        });
        Ok((results, partial))
    }

    async fn native_candidates(
        &self,
        requested: Option<&str>,
        directory: Option<&Path>,
        cx: &mut AsyncApp,
    ) -> Result<(BTreeSet<PathBuf>, bool)> {
        const LIMIT: usize = 256;
        let tree = self.tree;
        let model = self.snapshot.clone();
        let (snapshot, index, mut candidates, access, fs) =
            self.project.read_with(cx, |project, cx| {
                let handle = project
                    .worktree_for_id(tree, cx)
                    .context("Java folder closed")?;
                let access = crate::java_project::generated::Access::new(project, tree, cx)
                    .context("Missing Java worktree")?;
                let index = project
                    .symbol_index
                    .as_ref()
                    .and_then(|index| index.upgrade())
                    .map(|index| index.read(cx).snapshot());
                let candidates = project
                    .opened_buffers(cx)
                    .into_iter()
                    .filter_map(|buffer| {
                        let file = buffer.read(cx).file()?;
                        let path = crate::ProjectPath::from_file(file.as_ref(), cx);
                        (path.worktree_id == tree && path.path.extension() == Some("java"))
                            .then(|| model.root.join(path.path.as_std_path()))
                    })
                    .collect::<BTreeSet<_>>();
                anyhow::Ok((
                    handle.read(cx).snapshot(),
                    index,
                    candidates,
                    access,
                    project.fs().clone(),
                ))
            })??;
        let requested = requested.map(str::to_owned);
        let directory = directory.map(Path::to_owned);
        let (mut candidates, missing, mut partial) = cx
            .background_spawn(async move {
                let mut partial = false;
                let mut missing = Vec::new();
                let allowed = |path: &Path| {
                    let Ok(relative) = path.strip_prefix(&model.root) else {
                        return false;
                    };
                    let Ok(relative) =
                        util::rel_path::RelPath::new(relative, snapshot.path_style())
                    else {
                        return false;
                    };
                    access.allows(path)
                        && snapshot.entry_for_path(&relative).is_some_and(|entry| {
                            entry.is_file()
                                && !entry.is_private
                                && !entry.is_external
                                && !entry.is_hidden
                                && !entry.is_ignored
                                && !entry.is_fifo
                                && entry.canonical_path.is_none()
                        })
                        && model.source_ownership(path).is_some_and(|(module, root)| {
                            directory
                                .as_ref()
                                .is_none_or(|directory| *directory == module.directory)
                                && root.is_some_and(|root| !root.test && root.generated.is_none())
                        })
                };
                let known = if requested.is_none() {
                    index
                        .map(|index| index.declaration_presence(&snapshot, "java", "main"))
                        .unwrap_or_default()
                } else {
                    Default::default()
                };
                let mut budget = 16 * 1024 * 1024u64;
                if let Some(main) = requested.as_deref() {
                    let package = main.rsplit_once('.').map_or("", |(package, _)| package);
                    candidates.retain(|path| {
                        path.parent().is_some_and(|dir| {
                            model.package_for_directory(dir).as_deref() == Some(package)
                        })
                    });
                }
                candidates.retain(|path| allowed(path));
                let mut consider = |file: &worktree::Entry| {
                    if file.path.extension() != Some("java")
                        || !file.is_file()
                        || known.get(&file.id) == Some(&false)
                    {
                        return true;
                    }
                    let path = model.root.join(file.path.as_std_path());
                    if candidates.contains(&path) || !allowed(&path) {
                        return true;
                    }
                    if known.contains_key(&file.id) {
                        candidates.insert(path);
                        if candidates.len() > LIMIT {
                            partial = true;
                            return false;
                        }
                    } else if file.size > budget || missing.len() >= 1024 {
                        partial = true;
                    } else {
                        budget -= file.size;
                        missing.push(path);
                    }
                    true
                };
                if let Some(main) = &requested {
                    // Package-private top-level classes may live in any .java
                    // file in the package. A filename hit in another module
                    // cannot prove that the saved name is unique.
                    let package = main.rsplit_once('.').map_or("", |(package, _)| package);
                    let directories = model
                        .modules()
                        .filter(|module| {
                            directory
                                .as_deref()
                                .is_none_or(|path| path == module.directory)
                        })
                        .flat_map(|module| model.package_directories(&module.directory, package))
                        .collect::<BTreeSet<_>>();
                    for dir in directories {
                        let Some(relative) = dir.strip_prefix(&model.root).ok().and_then(|path| {
                            util::rel_path::RelPath::new(path, snapshot.path_style()).ok()
                        }) else {
                            continue;
                        };
                        if !snapshot.child_entries(&relative).all(&mut consider) {
                            break;
                        }
                    }
                } else {
                    for file in snapshot.files(false, 0) {
                        if !consider(file) {
                            break;
                        }
                    }
                }
                (candidates, missing, partial)
            })
            .await;
        // A revoked worktree must not keep feeding the cold scan. Check the
        // original grant again between bounded batches and before querying JDT.
        for batch in missing.chunks(32) {
            if candidates.len() >= LIMIT {
                partial = true;
                break;
            }
            self.server(cx)?;
            let paths = batch.to_owned();
            let fs = fs.clone();
            let (matches, incomplete) = cx
                .background_spawn(async move {
                    let mut matches = Vec::new();
                    let mut incomplete = false;
                    for path in paths {
                        match crate::java_project::source::read_document(&path, &fs).await {
                            Ok(text) => {
                                if text.to_string().contains("main") {
                                    matches.push(path);
                                }
                            }
                            Err(_) => incomplete = true,
                        }
                    }
                    (matches, incomplete)
                })
                .await;
            partial |= incomplete;
            candidates.extend(matches);
        }
        partial |= candidates.len() > LIMIT;
        Ok((candidates.into_iter().take(LIMIT).collect(), partial))
    }

    pub(super) async fn mains(&self, cx: &mut AsyncApp) -> Result<Vec<MainClass>> {
        let entries: Vec<Entry> = self
            .command(
                "vscode.java.resolveMainClass",
                vec![json!(uri(&self.snapshot.root)?)],
                cx,
            )
            .await?;
        ensure!(entries.len() <= 16384, "Too many Java entry points");
        let mut mains = Vec::new();
        for entry in entries {
            if class_name(&entry.main_class)
                && self
                    .source(&entry.project_name, &entry.file_path, false, cx)
                    .is_ok()
            {
                mains.push(MainClass {
                    module: entry.project_name,
                    main_class: entry.main_class,
                    path: entry.file_path,
                });
            }
        }
        mains.sort_by(|left, right| {
            (&left.module, &left.main_class).cmp(&(&right.module, &right.main_class))
        });
        Ok(mains)
    }

    async fn classes(&self, cx: &mut AsyncApp) -> Result<Vec<TestClass>> {
        let projects: Vec<TestItem> = self
            .command(
                "vscode.java.test.findJavaProjects",
                vec![json!(uri(&self.snapshot.root)?)],
                cx,
            )
            .await?;
        let mut classes = Vec::new();
        let mut seen = BTreeSet::new();
        for item in projects {
            let module = self.module(&item.project_name)?;
            let project_uri = item
                .uri
                .as_deref()
                .context("Missing JDT test project URI")?
                .parse::<lsp::Uri>()?;
            ensure!(
                item.test_level == 3
                    && project_uri.to_file_path().ok().as_ref() == Some(&module.directory)
                    && item.jdt_handler.starts_with('=')
                    && item.jdt_handler.len() < 2048
                    && seen.insert(item.project_name.clone()),
                "Test project does not match this import"
            );
            let results: Vec<TestItem> = self
                .command(
                    "vscode.java.test.findTestPackagesAndTypes",
                    vec![json!(item.jdt_handler)],
                    cx,
                )
                .await?;
            for package in results {
                package.classes(&item.project_name, &mut classes)?;
            }
        }
        for class in &classes {
            self.source(&class.module, &class.path, true, cx)?;
        }
        classes
            .sort_by(|left, right| (&left.module, &left.class).cmp(&(&right.module, &right.class)));
        Ok(classes)
    }
}

impl JavaCatalog {
    pub(super) async fn applications(binding: Binding, cx: &mut AsyncApp) -> Result<Self> {
        let mut warnings = Vec::new();
        let applications = match binding.application_entries(None, None, cx).await {
            Ok((items, partial)) => {
                if partial {
                    warnings.push(i18n::t("Some Java main classes have not been checked. Open the source file and refresh.").to_owned());
                }
                items
            }
            Err(error) => {
                warnings.push(error.to_string());
                Vec::new()
            }
        };
        binding.server(cx)?;
        Ok(Self {
            tree: binding.tree,
            revision: binding.snapshot.revision,
            applications,
            classes: Vec::new(),
            warnings,
            binding,
            complete: false,
        })
    }

    pub(super) async fn discover(binding: Binding, cx: &mut AsyncApp) -> Result<Self> {
        let mut catalog = Self::applications(binding, cx).await?;
        let binding = &catalog.binding;
        let classes = if binding.require_tools {
            binding.classes(cx).await
        } else {
            Err(anyhow::anyhow!(i18n::t(
                "Java Run is available for verified main classes. Install Java debug and test tools for debugging and test discovery."
            )))
        };
        match classes {
            Ok(items) => {
                catalog.complete = true;
                catalog.classes = items;
            }
            Err(error) => catalog.warnings.push(error.to_string()),
        }
        binding.server(cx)?;
        Ok(catalog)
    }

    pub fn is_current(&self, cx: &mut App) -> bool {
        self.binding
            .project
            .update(cx, |project, cx| self.binding.check(project, cx).is_ok())
            .unwrap_or(false)
    }

    pub fn methods(&self, class: &TestClass, cx: &mut App) -> Task<Result<Vec<TestMethod>>> {
        let binding = self.binding.clone();
        let selected = self
            .classes
            .iter()
            .find(|candidate| *candidate == class)
            .cloned();
        cx.spawn(async move |cx| {
            let selected = selected.context("Unknown Java test class")?;
            Self::method_list(&binding, &selected, cx).await
        })
    }

    pub(super) async fn method_list(
        binding: &Binding,
        class: &TestClass,
        cx: &mut AsyncApp,
    ) -> Result<Vec<TestMethod>> {
        binding.source(&class.module, &class.path, true, cx)?;
        let items: Vec<TestItem> = binding
            .command(
                "vscode.java.test.findTestTypesAndMethods",
                vec![json!(uri(&class.path)?)],
                cx,
            )
            .await?;
        let mut methods = BTreeMap::new();
        for item in items {
            item.methods(class, &mut methods)?;
        }
        let mut methods = methods
            .into_iter()
            .map(|(name, line)| TestMethod { name, line })
            .collect::<Vec<_>>();
        methods.sort_by_key(|item| item.line);
        Ok(methods)
    }

    pub(super) async fn selectors(
        &self,
        module: &str,
        spec: &TestSpec,
        relation: Option<&crate::java_context::TestRelation>,
        cx: &mut AsyncApp,
    ) -> Result<Vec<String>> {
        ensure!(self.complete, "Refresh Java test discovery");
        let selected = select(&self.classes, module, spec)?;
        for selector in &selected {
            if let Some((class, method)) = selector.split_once('#') {
                let target = self
                    .classes
                    .iter()
                    .find(|item| item.module == module && item.class == class)
                    .context("Test not found")?;
                let methods = Self::method_list(&self.binding, target, cx).await?;
                ensure!(
                    methods.iter().any(|item| item.name == method
                        && relation.is_none_or(|relation| relation.matches_location(
                            self.tree,
                            &target.path,
                            item.line
                        ))),
                    "JDT LS did not discover the selected method"
                );
            }
        }
        Ok(selected)
    }
}

fn select(classes: &[TestClass], module: &str, spec: &TestSpec) -> Result<Vec<String>> {
    ensure!(spec.names.len() <= 1024, "Too many Java test selectors");
    let mut counts = BTreeMap::new();
    for class in classes {
        *counts.entry(class.class.as_str()).or_insert(0usize) += 1;
    }
    let candidates = classes
        .iter()
        .filter(|item| item.module == module)
        .map(|item| item.class.as_str())
        .collect::<BTreeSet<_>>();
    let mut targets = BTreeSet::new();
    match spec.scope {
        TestScope::Module | TestScope::Package => {
            let package = if spec.scope == TestScope::Package {
                let [package] = spec.names.as_slice() else {
                    anyhow::bail!("Choose one test package")
                };
                Some(package.as_str())
            } else {
                ensure!(spec.names.is_empty(), "Unexpected module selector");
                None
            };
            for class in candidates {
                let (owner, simple) = class.rsplit_once('.').unwrap_or(("", class));
                let integration = simple.starts_with("IT")
                    || simple.ends_with("IT")
                    || simple.ends_with("ITCase");
                if package.is_none_or(|name| name == owner) && integration == spec.integration {
                    targets.insert(class.to_string());
                }
            }
        }
        TestScope::Class | TestScope::Method | TestScope::Failed => {
            ensure!(
                spec.names.len() == 1 || spec.scope == TestScope::Failed,
                "Choose one test"
            );
            for name in &spec.names {
                let (class, method) = name
                    .split_once('#')
                    .map_or((name.as_str(), None), |(class, method)| {
                        (class, Some(method))
                    });
                ensure!(
                    candidates.contains(class)
                        && method.is_none_or(identifier)
                        && match spec.scope {
                            TestScope::Class => method.is_none(),
                            TestScope::Method => method.is_some(),
                            _ => true,
                        },
                    "Unrecognized Java test selector"
                );
                targets.insert(name.clone());
            }
        }
    }
    ensure!(
        !targets.is_empty(),
        "No tests match the selected module, scope and runner"
    );
    for name in &targets {
        let class = name.split('#').next().context("Empty Java test selector")?;
        ensure!(
            counts.get(class) == Some(&1),
            "Test class occurs in multiple modules. Maven could run the wrong test"
        );
    }
    Ok(targets.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn class(module: &str, name: &str) -> TestClass {
        TestClass {
            module: module.into(),
            class: name.into(),
            path: PathBuf::new(),
            engine: "JUnit 5".into(),
            line: 1,
        }
    }
    #[test]
    fn scopes_do_not_turn_into_maven_patterns() -> Result<()> {
        let mut classes = vec![
            class("app", "p.CheckTest"),
            class("app", "p.CheckIT"),
            class("app", "p.sub.InnerTest"),
            class("lib", "p.Other"),
        ];
        let mut spec = TestSpec {
            scope: TestScope::Package,
            names: vec!["p".into()],
            integration: false,
        };
        assert_eq!(select(&classes, "app", &spec)?, ["p.CheckTest"]);
        spec.integration = true;
        assert_eq!(select(&classes, "app", &spec)?, ["p.CheckIT"]);
        spec.scope = TestScope::Method;
        spec.names = vec!["p.CheckTest#*".into()];
        assert!(select(&classes, "app", &spec).is_err());
        spec.names = vec!["p.CheckTest#works".into()];
        assert!(select(&classes, "app", &spec).is_ok());
        classes.push(class("lib", "p.CheckTest"));
        assert!(select(&classes, "app", &spec).is_err());
        Ok(())
    }
}
