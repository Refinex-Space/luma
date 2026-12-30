mod application_paths;
mod catalog;
mod configuration;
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
pub use configuration::ApplicationFile;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task, WeakEntity};
pub(super) use launch::JavaSession;
pub(crate) use launch::prepare;
pub(crate) use launch::{BootDebug, BootRuntime};
pub use launch::{PreparedJavaApplication, is_application, validate_scenario};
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
    trust: crate::trusted_worktrees::WorktreeTrustVersion,
    require_tools: bool,
    configuration_revision: Option<(gpui::EntityId, u64)>,
}

fn configuration_revision(project: &Project, cx: &App) -> Option<(gpui::EntityId, u64)> {
    let inventory = project.task_store().read(cx).task_inventory()?;
    Some((
        inventory.entity_id(),
        inventory.read(cx).configuration_revision(),
    ))
}

fn same_runtime_settings(
    previous: &settings::JdkSettingsContent,
    current: &settings::JdkSettingsContent,
    root: &Path,
) -> bool {
    let Some(key) = root.to_str() else {
        return false;
    };
    let original = previous
        .projects
        .as_ref()
        .and_then(|projects| projects.get(key));
    let selected = current
        .projects
        .as_ref()
        .and_then(|projects| projects.get(key));
    original == selected
        && previous.hidden == current.hidden
        && previous.homes == current.homes
        && (selected.is_some_and(|config| config.sdk.is_some())
            || previous.default == current.default)
}

pub fn run_jdk_selection(
    snapshot: &JavaProjectSnapshot,
    module: &JavaModule,
    settings: &settings::JdkSettingsContent,
    label: &str,
) -> java_runtime::JdkSelection {
    let mut selection = java_runtime::resolve_jdk(
        settings,
        &snapshot.root,
        Some(&module.directory),
        JdkRole::Run,
        Some(label),
    );
    selection.home = selection
        .home
        .or_else(|| module.compiler.vm_location.clone())
        .or_else(|| snapshot.default_sdk.clone());
    let target = module.compiler.target.as_deref().and_then(|target| {
        target
            .strip_prefix("1.")
            .unwrap_or(target)
            .parse::<u32>()
            .ok()
    });
    selection.language_level = target.max(selection.language_level);
    selection
}

pub fn application_jdk<'a>(
    inventory: &'a java_runtime::JdkInventory,
    selection: &java_runtime::JdkSelection,
    version: Option<u32>,
) -> Result<&'a java_runtime::JdkInstallation> {
    let configured = selection
        .home
        .as_deref()
        .and_then(|home| inventory.installation(home));
    let installation = if let Some(version) = version {
        // A project file can request a Java release, never an executable path.
        // Preserve a local per-configuration binding when several vendors match.
        if let Some(installation) = configured.filter(|jdk| jdk.major == version) {
            installation
        } else {
            let mut matches = inventory.installations.iter().filter(|jdk| {
                jdk.major == version
                    && java_runtime::compatibility_issue(
                        jdk,
                        JdkRole::Run,
                        selection.language_level,
                    )
                    .is_none()
            });
            let installation = matches.next().context(i18n::t(
                "No compatible JDK for this release. Check Project Structure.",
            ))?;
            ensure!(
                matches.next().is_none(),
                "{}",
                i18n::t("Several JDKs match. Choose a run JDK in Project Structure.")
            );
            installation
        }
    } else {
        configured.context(i18n::t("Select a project, module or run JDK"))?
    };
    java_runtime::check_compatibility(installation, JdkRole::Run, selection.language_level)?;
    Ok(installation)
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
        let trust = crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
            .and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
            })
            .context("Trust the project before running a Java application")?;
        let binding = Self {
            project: cx.weak_entity(),
            snapshot,
            tree,
            server: Arc::downgrade(&server),
            id,
            version,
            jdks: java_runtime::jdk_settings(cx),
            trust,
            require_tools,
            configuration_revision: configuration_revision(project, cx),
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
                && same_runtime_settings(
                    &self.jdks,
                    &java_runtime::jdk_settings(cx),
                    &self.snapshot.root
                )
                && crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx).and_then(
                    |trust| trust.read(cx).worktree_trust_version(
                        &project.worktree_store(),
                        self.tree,
                        cx
                    )
                ) == Some(self.trust),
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
        let failure = match name {
            "vscode.java.startDebugSession" => i18n::t(
                "Could not start the Java debugger. Check the debug tools and restart JDT LS.",
            ),
            "vscode.java.resolveMainClass" => {
                i18n::t("Could not discover Java main classes. Refresh the project import.")
            }
            "vscode.java.buildWorkspace" => {
                i18n::t("JDT LS could not build the selected Java module.")
            }
            "java.project.getClasspaths" => {
                i18n::t("Could not resolve the Java classpath. Refresh the project import.")
            }
            _ => i18n::t("Could not discover Java tests. Check the test tools and restart JDT LS."),
        };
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
            .map_err(|_| anyhow::anyhow!(failure))?
            .context(failure)?;
        self.server(cx)?;
        serde_json::from_value(value).map_err(|_| anyhow::anyhow!(failure))
    }

    fn application_settings(&self) -> settings::JdkSettingsContent {
        let mut settings = self.jdks.clone();
        let snapshot = &self.snapshot;
        let homes = settings.homes.get_or_insert_default();
        homes.extend(
            snapshot
                .modules()
                .filter_map(|module| module.compiler.vm_location.as_ref())
                .chain(snapshot.default_sdk.as_ref())
                .filter_map(|path| path.to_str().map(str::to_owned)),
        );
        homes.sort_unstable();
        homes.dedup();
        settings
    }

    async fn runtime(
        &self,
        name: &str,
        label: &str,
        version: Option<u32>,
        cx: &mut AsyncApp,
    ) -> Result<PathBuf> {
        let module = self.module(name)?;
        let selection = run_jdk_selection(&self.snapshot, module, &self.jdks, label);
        let settings = version.map(|version| (version, self.application_settings()));
        let roots = self
            .project
            .read_with(cx, |project, cx| project.local_java_roots(cx))?;
        let java = cx
            .background_spawn(async move {
                let jdk = if let Some((version, settings)) = settings {
                    let inventory = java_runtime::scan_jdks(&settings, &roots);
                    application_jdk(&inventory, &selection, Some(version))?.clone()
                } else {
                    let home = selection
                        .home
                        .context(i18n::t("Select a project, module or run JDK"))?;
                    java_runtime::inspect_jdk(&home, &roots)?
                };
                java_runtime::check_compatibility(&jdk, JdkRole::Run, selection.language_level)?;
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

    pub fn java_application_catalog(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<(JavaCatalog, java_runtime::JdkInventory)>> {
        let binding = Binding::for_launch(self, tree, false, cx);
        let roots = self.local_java_roots(cx);
        cx.spawn(async move |_, cx| {
            let binding = binding?;
            let settings = binding.application_settings();
            let jdks =
                cx.background_spawn(async move { java_runtime::scan_jdks(&settings, &roots) });
            let catalog = JavaCatalog::applications(binding, cx).await?;
            let inventory = jdks.await;
            catalog.binding.server(cx)?;
            Ok((catalog, inventory))
        })
    }

    pub fn java_catalog(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<JavaCatalog>> {
        let tools = self
            .java_projects_for_worktree(tree)
            .any(|(id, _)| self.lsp_store().read(cx).java_debug_tools_loaded(id));
        let binding = Binding::for_launch(self, tree, tools, cx);
        cx.spawn(async move |_, cx| JavaCatalog::discover(binding?, cx).await)
    }
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub mod fixture;
#[cfg(all(test, target_os = "macos"))]
pub(crate) mod integration;
