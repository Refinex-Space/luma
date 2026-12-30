mod catalog;
mod launch;
mod tests_run;
pub mod tools;

use crate::{
    Project, WorktreeId,
    java_project::{JavaModule, JavaProjectSnapshot, JavaSemanticState, JavaSemanticVersion},
    java_runtime::{self, JdkRole},
};
use anyhow::{Context as _, Result, ensure};
pub use catalog::{JavaCatalog, MainClass, TestClass, TestMethod};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task, WeakEntity};
pub(super) use launch::JavaSession;
pub(crate) use launch::prepare;
pub use launch::validate_scenario;
pub(crate) use launch::{BootDebug, BootRuntime};
use lsp::{LanguageServer, LanguageServerId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};
use task::DebugScenario;
pub(crate) use tests_run::Runs;
pub use tests_run::{JavaTestResult, TestState};

#[derive(Clone)]
struct Binding {
    project: WeakEntity<Project>,
    snapshot: Arc<JavaProjectSnapshot>,
    tree: WorktreeId,
    server: Weak<LanguageServer>,
    id: LanguageServerId,
    version: JavaSemanticVersion,
    jdks: settings::JdkSettingsContent,
    require_tools: bool,
}

impl Binding {
    fn new(project: &Project, tree: WorktreeId, cx: &mut Context<Project>) -> Result<Self> {
        Self::for_launch(project, tree, true, cx)
    }

    fn for_launch(
        project: &Project,
        tree: WorktreeId,
        require_tools: bool,
        cx: &mut Context<Project>,
    ) -> Result<Self> {
        let version = match project.java_semantic_state(tree, None) {
            JavaSemanticState::Ready(version) => version,
            JavaSemanticState::Untracked => {
                anyhow::bail!("Open a Java file and wait for JDT LS to import the project")
            }
            JavaSemanticState::Ambiguous => {
                anyhow::bail!("Multiple Java language servers own this worktree")
            }
            _ => anyhow::bail!("Wait for Java project synchronization"),
        };
        let id = version.server;
        let snapshot = project
            .java_project(tree)
            .and_then(|state| state.snapshot())
            .context("No Java project classpath")?
            .clone();
        let server = project
            .lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(id, tree, cx))?;
        let binding = Self {
            project: cx.weak_entity(),
            snapshot,
            tree,
            server: Arc::downgrade(&server),
            id,
            version,
            jdks: java_runtime::jdk_settings(cx),
            require_tools,
        };
        binding.check(project, cx)?;
        Ok(binding)
    }

    fn check(&self, project: &Project, cx: &mut App) -> Result<Arc<LanguageServer>> {
        ensure!(
            project.is_local() && !project.is_shared(),
            "Java debugging and tests require an unshared local workspace"
        );
        let state = project
            .java_project(self.tree)
            .context("Java project closed or changed")?;
        ensure!(
            project.java_semantic_state(self.tree, None) == JavaSemanticState::Ready(self.version)
                && state
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.root == self.snapshot.root)
                && self.jdks == java_runtime::jdk_settings(cx),
            "Java classpath or JDK changed. Refresh before running"
        );
        let server = project
            .lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(self.id, self.tree, cx))?;
        ensure!(
            self.server.ptr_eq(&Arc::downgrade(&server)),
            "JDT LS was restarted"
        );
        ensure!(
            !self.require_tools
                || project
                    .lsp_store()
                    .read(cx)
                    .java_debug_tools_loaded(self.id),
            "Install Java debug and test tools, then restart JDT LS"
        );
        Ok(server)
    }

    fn server(&self, cx: &mut AsyncApp) -> Result<Arc<LanguageServer>> {
        self.project
            .update(cx, |project, cx| self.check(project, cx))?
    }

    fn module(&self, name: &str) -> Result<&JavaModule> {
        let mut matches = self
            .snapshot
            .modules()
            .filter(|module| module.name.as_deref() == Some(name));
        let module = matches
            .next()
            .context("JDT project is not in the current import")?;
        ensure!(matches.next().is_none(), "Ambiguous JDT project name");
        Ok(module)
    }

    fn source(&self, module: &str, path: &Path, test: bool, cx: &mut AsyncApp) -> Result<()> {
        let owner = self.module(module)?;
        ensure!(
            owner.roots.iter().any(|root| root.test == test
                && root.generated.is_none()
                && path.starts_with(&root.path))
                && path.extension().is_some_and(|ext| ext == "java"),
            "Source is not in the selected Java module"
        );
        self.project.update(cx, |project, cx| {
            let (tree, relative) = project
                .find_worktree(path, cx)
                .context("Source outside the Java worktree")?;
            let tree = tree.read(cx);
            let settings = tree
                .as_local()
                .context("Local Java project required")?
                .settings();
            ensure!(
                tree.id() == self.tree
                    && !settings.is_path_excluded(&relative)
                    && !settings.is_path_private(&relative)
                    && relative
                        .ancestors()
                        .all(|path| tree
                            .entry_for_path(path)
                            .is_none_or(|entry| !entry.is_external
                                && !entry.is_private
                                && entry.canonical_path.is_none())),
                "External or private Java source"
            );
            Ok(())
        })?
    }

    async fn command<T: DeserializeOwned>(
        &self,
        name: &'static str,
        arguments: Vec<Value>,
        cx: &mut AsyncApp,
    ) -> Result<T> {
        let server = self.server(cx)?;
        let value = server
            .request::<lsp::request::ExecuteCommand>(
                lsp::ExecuteCommandParams {
                    command: name.to_owned(),
                    arguments,
                    ..Default::default()
                },
                Duration::from_secs(60),
            )
            .await
            .into_response()
            .map_err(|_| anyhow::anyhow!("JDT LS could not complete {name}"))?
            .with_context(|| format!("JDT LS returned no data for {name}"))?;
        self.server(cx)?;
        serde_json::from_value(value).with_context(|| format!("Invalid response to {name}"))
    }

    async fn runtime(&self, name: &str, label: &str, cx: &mut AsyncApp) -> Result<PathBuf> {
        let module = self.module(name)?;
        let selection = java_runtime::resolve_jdk(
            &self.jdks,
            &self.snapshot.root,
            Some(&module.directory),
            JdkRole::Run,
            Some(label),
        );
        let home = selection
            .home
            .or_else(|| module.compiler.vm_location.clone())
            .or_else(|| self.snapshot.default_sdk.clone())
            .context("Select a project, module or run JDK")?;
        let level = module
            .compiler
            .target
            .as_deref()
            .and_then(|target| {
                target
                    .strip_prefix("1.")
                    .unwrap_or(target)
                    .parse::<u32>()
                    .ok()
            })
            .max(selection.language_level);
        let roots = self
            .project
            .read_with(cx, |project, cx| project.local_java_roots(cx))?;
        let java = cx
            .background_spawn(async move {
                let jdk = java_runtime::inspect_jdk(&home, &roots)?;
                java_runtime::check_compatibility(&jdk, JdkRole::Run, level)?;
                anyhow::Ok(
                    jdk.home
                        .join("bin")
                        .join(format!("java{}", std::env::consts::EXE_SUFFIX)),
                )
            })
            .await?;
        self.server(cx)?;
        Ok(java)
    }

    async fn classpath(
        &self,
        module: &str,
        source: &Path,
        test: bool,
        cx: &mut AsyncApp,
    ) -> Result<Classpath> {
        self.source(module, source, test, cx)?;
        let uri = lsp::Uri::from_file_path(source)
            .ok()
            .context("Invalid Java source path")?;
        let scope = if test { "test" } else { "runtime" };
        let paths: Classpath = self
            .command(
                "java.project.getClasspaths",
                vec![json!(uri), json!(json!({"scope":scope}).to_string())],
                cx,
            )
            .await?;
        let directory = self.module(module)?.directory.clone();
        let source = source.to_owned();
        cx.background_spawn(async move {
            paths.validate(&directory, &source)?;
            Ok(paths)
        })
        .await
    }
}

#[derive(Deserialize)]
struct Classpath {
    #[serde(rename = "projectRoot")]
    project_root: lsp::Uri,
    classpaths: Vec<PathBuf>,
    modulepaths: Vec<PathBuf>,
}

impl Classpath {
    fn validate(&self, module: &Path, source: &Path) -> Result<()> {
        ensure!(
            self.project_root.to_file_path().ok().as_deref() == Some(module)
                && self.project_root.host().is_none()
                && self.project_root.query().is_none()
                && self.project_root.fragment().is_none(),
            "JDT LS returned another module's classpath"
        );
        ensure!(
            source.is_file() && source.canonicalize()?.starts_with(module.canonicalize()?),
            "Missing or external Java source"
        );
        let count = self.classpaths.len() + self.modulepaths.len();
        ensure!(
            (1..=32768).contains(&count),
            "Missing or excessive Java classpath"
        );
        for path in self.classpaths.iter().chain(&self.modulepaths) {
            ensure!(
                path.is_absolute()
                    && !path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    && path
                        .to_str()
                        .is_some_and(|value| !value.contains(['\r', '\n', '\0'])),
                "Invalid Java classpath entry"
            );
        }
        std::env::join_paths(&self.classpaths)?;
        std::env::join_paths(&self.modulepaths)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestScope {
    Method,
    Class,
    Package,
    Module,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestSpec {
    pub scope: TestScope,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub integration: bool,
}

pub fn scenario(label: String, config: Value) -> DebugScenario {
    DebugScenario {
        label: label.into(),
        adapter: dap::JAVA_JDT.into(),
        build: None,
        config,
        tcp_connection: None,
    }
}

impl Project {
    pub fn install_java_debug_tools(&self, cx: &mut Context<Self>) -> Task<Result<usize>> {
        if !self.is_local() || self.is_shared() {
            return Task::ready(Err(anyhow::anyhow!(
                "Install Java tools from a local workspace"
            )));
        }
        let roots = self.local_java_roots(cx);
        let client = self.client().http_client();
        cx.background_spawn(async move { tools::install(client, roots).await })
    }

    pub fn check_java_run_access(&self, tree: WorktreeId, cx: &mut Context<Self>) -> Result<()> {
        Binding::new(self, tree, cx).map(|_| ())
    }

    pub fn java_catalog(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<JavaCatalog>> {
        let binding = Binding::new(self, tree, cx);
        cx.spawn(async move |_, cx| JavaCatalog::discover(binding?, cx).await)
    }
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub mod fixture;
#[cfg(all(test, target_os = "macos"))]
pub(crate) mod integration;
