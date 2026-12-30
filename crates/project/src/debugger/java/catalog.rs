use super::*;
use crate::java_project::parse_java_uri;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainClass {
    pub module: String,
    pub main_class: String,
    pub path: PathBuf,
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
    pub(super) async fn discover(binding: Binding, cx: &mut AsyncApp) -> Result<Self> {
        let mut warnings = Vec::new();
        let applications = match binding.mains(cx).await {
            Ok(items) => items,
            Err(error) => {
                warnings.push(error.to_string());
                Vec::new()
            }
        };
        let classes = binding.classes(cx).await;
        let complete = classes.is_ok();
        let classes = match classes {
            Ok(items) => items,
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
            classes,
            warnings,
            binding,
            complete,
        })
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
