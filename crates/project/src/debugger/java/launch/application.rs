use super::*;
use crate::{
    ProjectPath,
    java_project::binary,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use std::{fs::File, io::Read as _, process::Command};
use task::{SpawnInTerminal, TaskId};

enum BuildProjects {}

impl lsp::request::Request for BuildProjects {
    type Params = Value;
    type Result = i32;
    const METHOD: &'static str = "java/buildProjects";
}

fn stale() -> &'static str {
    i18n::t("The Java application changed. Check its module, save your changes and run again.")
}

#[derive(Clone)]
struct Inputs {
    path: ProjectPath,
    entry: worktree::Entry,
    revision: u64,
    configurations: Option<(gpui::EntityId, u64)>,
    trust: WorktreeTrustVersion,
}

impl Inputs {
    fn capture(binding: &Binding, source: &Path, project: &Project, cx: &App) -> Result<Self> {
        let path = project.find_project_path(source, cx).context(stale())?;
        ensure!(
            path.worktree_id == binding.tree
                && crate::symbol_index::can_navigate(project, &path, false, cx)
                && !project.is_generated_java(source),
            "{}",
            stale()
        );
        let entry = project.entry_for_path(&path, cx).context(stale())?.clone();
        let trust = TrustedWorktrees::try_get_global(cx)
            .and_then(|store| {
                store
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), binding.tree, cx)
            })
            .context(stale())?;
        let inputs = Self {
            path,
            entry,
            revision: project.java_source_revision(binding.tree),
            configurations: binding.configuration_revision,
            trust,
        };
        inputs.check(project, cx)?;
        Ok(inputs)
    }

    fn check(&self, project: &Project, cx: &App) -> Result<()> {
        let tree = self.path.worktree_id;
        ensure!(
            project.is_local()
                && !project.is_shared()
                && project.entry_for_path(&self.path, cx) == Some(&self.entry)
                && project.java_source_revision(tree) == self.revision
                && configuration_revision(project, cx) == self.configurations
                && TrustedWorktrees::try_get_global(cx).and_then(|store| {
                    store
                        .read(cx)
                        .worktree_trust_version(&project.worktree_store(), tree, cx)
                }) == Some(self.trust),
            "{}",
            stale()
        );
        ensure!(
            project
                .get_open_buffer(&self.path, cx)
                .is_none_or(|buffer| {
                    let buffer = buffer.read(cx);
                    !buffer.is_dirty() && !buffer.has_conflict()
                }),
            "{}",
            i18n::t("Save the Java source file before launching the application.")
        );
        Ok(())
    }
}

/// A single verified launch in an imported local project. Task history receives
/// only a display label; the actual argument vector stays in the launch path.
#[derive(Clone)]
pub struct PreparedJavaApplication {
    binding: Binding,
    program: Arc<Program>,
    inputs: Arc<Inputs>,
    jdk_version: Option<u32>,
    label: String,
    id: TaskId,
}

impl PreparedJavaApplication {
    pub fn tree(&self) -> WorktreeId {
        self.binding.tree
    }

    pub fn module(&self) -> &str {
        &self.program.module
    }

    pub fn main_class(&self) -> MainClass {
        MainClass {
            module: self.program.module.clone(),
            main_class: self.program.main.clone(),
            path: self
                .binding
                .snapshot
                .root
                .join(self.inputs.path.path.as_std_path()),
        }
    }

    pub fn task(&self) -> SpawnInTerminal {
        SpawnInTerminal {
            id: self.id.clone(),
            label: self.label.clone(),
            full_label: self.label.clone(),
            cwd: Some(self.program.cwd.clone()),
            show_command: false,
            // Run reports the actual exit code independently of the application output.
            show_summary: false,
            show_rerun: false,
            use_new_terminal: true,
            allow_concurrent_runs: true,
            reveal_target: task::RevealTarget::Dock,
            ..Default::default()
        }
    }

    pub fn check(&self, project: &Project, cx: &mut App) -> Result<()> {
        self.inputs.check(project, cx)?;
        self.binding.check(project, cx)?;
        Ok(())
    }

    pub(crate) async fn command(&self, cx: &mut AsyncApp) -> Result<Command> {
        self.revalidate(cx).await?;
        self.program.jvm_command(None)
    }

    pub(crate) async fn revalidate(&self, cx: &mut AsyncApp) -> Result<()> {
        let (roots, source) = self.binding.project.update(cx, |project, cx| {
            self.check(project, cx)?;
            let path = project
                .absolute_path(&self.inputs.path, cx)
                .context(stale())?;
            anyhow::Ok((project.local_java_roots(cx), path))
        })??;
        let module = self.binding.module(&self.program.module)?.directory.clone();
        let program = self.program.clone();
        let model = self.binding.snapshot.clone();
        let version = self.jdk_version;
        cx.background_spawn(async move {
            let (_, output) = application_paths::verify(
                &model,
                &roots,
                &module,
                &source,
                &program.main,
                &program.runtime.classpath,
            )
            .await?;
            let module_name = launch_module(&program.runtime.classpath, &output)?;
            ensure!(module_name == program.runtime.module_name, "{}", stale());
            let home = program
                .executable
                .parent()
                .and_then(Path::parent)
                .context(stale())?;
            let jdk = java_runtime::inspect_jdk(home, &roots)?;
            ensure!(
                jdk.home == home && version.is_none_or(|version| version == jdk.major),
                "{}",
                stale()
            );
            check_directory(&model.root, &roots, &program.cwd)
        })
        .await?;
        self.binding
            .project
            .update(cx, |project, cx| self.check(project, cx))?
    }

    pub(super) fn before_launch(&self, cx: &mut App) -> Result<()> {
        self.binding
            .project
            .update(cx, |project, cx| self.check(project, cx))?
    }

    pub(super) fn program(&self) -> &Arc<Program> {
        &self.program
    }
}

fn check_directory(root: &Path, roots: &[PathBuf], cwd: &Path) -> Result<()> {
    let relative = cwd.strip_prefix(root).context(stale())?;
    ensure!(
        !relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
            && cwd.is_dir()
            && cwd.canonicalize()? == root.canonicalize()?.join(relative)
            && !roots
                .iter()
                .any(|other| other != root && other.starts_with(root) && cwd.starts_with(other)),
        "{}",
        i18n::t("Choose a working directory inside the selected Java project.")
    );
    Ok(())
}

fn launch_module(paths: &Classpath, output: &Path) -> Result<Option<String>> {
    if !paths.modulepaths.iter().any(|path| path == output) {
        return Ok(None);
    }
    let mut descriptor = Vec::new();
    File::open(output.join("module-info.class"))?
        .take(binary::MAX_CLASS as u64 + 1)
        .read_to_end(&mut descriptor)?;
    Ok(Some(binary::module_name(&descriptor)?))
}

impl ApplicationPaths {
    fn compiled(mut classpath: Classpath, output: &Path, sources: Vec<PathBuf>) -> Result<Self> {
        let module_name = launch_module(&classpath, output)?;
        if let Some(index) = classpath.modulepaths.iter().position(|path| path == output) {
            // JPMS resolves a repeated module name from the first matching
            // entry. Keep the verified project output ahead of other modules.
            classpath.modulepaths[..=index].rotate_right(1);
        }
        Ok(Self {
            classpath,
            module_name,
            sources,
        })
    }
}

impl Binding {
    pub(super) async fn build_application(
        &self,
        module: &str,
        source: &Path,
        main: &str,
        cx: &mut AsyncApp,
    ) -> Result<ApplicationPaths> {
        self.source(module, source, false, cx)?;
        let file = lsp::Uri::from_file_path(source).ok().context(stale())?;
        let status = self
            .server(cx)?
            .request::<BuildProjects>(
                json!({"identifiers":[{"uri":file}],"isFullBuild":false}),
                Duration::from_secs(90),
            )
            .await
            .into_response()
            .map_err(|_| {
                anyhow::anyhow!(i18n::t("JDT LS could not build the selected Java module."))
            })?;
        ensure!(
            status == 1,
            "{}",
            i18n::t("Java build failed or was cancelled. Check project diagnostics.")
        );
        let classpath = self.classpath(module, source, false, cx).await?;
        let roots = self
            .project
            .read_with(cx, |project, cx| project.local_java_roots(cx))?;
        let directory = self.module(module)?.directory.clone();
        let model = self.snapshot.clone();
        let source = source.to_owned();
        let main = main.to_owned();
        let runtime = cx
            .background_spawn(async move {
                let (sources, output) = application_paths::verify(
                    &model, &roots, &directory, &source, &main, &classpath,
                )
                .await?;
                ApplicationPaths::compiled(classpath, &output, sources)
            })
            .await?;
        self.server(cx)?;
        Ok(runtime)
    }
}

fn select_main<'a>(
    entries: &'a [MainClass],
    main: &str,
    project: Option<&str>,
    directory: Option<&Path>,
) -> Result<&'a MainClass> {
    let mut matches = entries.iter().filter(|entry| {
        entry.main_class == main
            && project.is_none_or(|name| name == entry.module)
            && directory.is_none_or(|directory| entry.path.starts_with(directory))
    });
    let entry = matches
        .next()
        .context(i18n::t("Main class not found in the selected module."))?;
    ensure!(
        matches.next().is_none(),
        "{}",
        i18n::t("This Java main class occurs in several modules. Select the module to run.")
    );
    Ok(entry)
}

pub(super) async fn prepare_application(
    binding: &Binding,
    label: String,
    config: Configuration,
    cx: &mut AsyncApp,
) -> Result<PreparedJavaApplication> {
    let main = config.main_class.context("Select a Java main class")?;
    let directory = config
        .module_directory
        .as_ref()
        .map(|path| binding.snapshot.root.join(path));
    let (entries, _) = binding
        .application_entries(Some(&main), directory.as_deref(), cx)
        .await?;
    let selected = select_main(
        &entries,
        &main,
        config.project_name.as_deref(),
        directory.as_deref(),
    )?;
    let module = binding.module(&selected.module)?.directory.clone();
    ensure!(
        directory.as_ref().is_none_or(|dir| *dir == module),
        "{}",
        stale()
    );
    let inputs = binding.project.read_with(cx, |project, cx| {
        Inputs::capture(binding, &selected.path, project, cx)
    })??;
    let executable = binding
        .runtime(&selected.module, &label, config.jdk_version, cx)
        .await?
        .java_executable();
    let cwd = config
        .cwd
        .map(|path| binding.snapshot.root.join(path))
        .unwrap_or_else(|| module.clone());
    let roots = binding
        .project
        .read_with(cx, |project, cx| project.local_java_roots(cx))?;
    let worktree = binding.snapshot.root.clone();
    let cwd = cx
        .background_spawn(async move {
            check_directory(&worktree, &roots, &cwd)?;
            anyhow::Ok(cwd)
        })
        .await?;
    binding
        .project
        .read_with(cx, |project, cx| inputs.check(project, cx))??;
    let runtime = binding
        .build_application(&selected.module, &selected.path, &main, cx)
        .await?;
    let id = TaskId(task::configuration_fingerprint((
        "java-application",
        &binding.snapshot.root,
        &module,
        &main,
        &label,
    ))?);
    let program = Program {
        executable,
        cwd,
        main,
        module: selected.module.clone(),
        runtime,
        args: config.args,
        vm_args: config.vm_args,
        env: config.env,
    };
    let prepared = PreparedJavaApplication {
        binding: binding.clone(),
        program: Arc::new(program),
        inputs: Arc::new(inputs),
        label,
        id,
        jdk_version: config.jdk_version,
    };
    binding
        .project
        .update(cx, |project, cx| prepared.check(project, cx))??;
    Ok(prepared)
}

impl Project {
    pub fn prepare_java_application(
        &self,
        tree: WorktreeId,
        scenario: DebugScenario,
        cx: &mut Context<Self>,
    ) -> Task<Result<PreparedJavaApplication>> {
        let binding = Binding::for_launch(self, tree, false, cx);
        cx.spawn(async move |_, cx| {
            ensure!(
                is_application(&scenario),
                "Choose a Java application configuration"
            );
            let config = Configuration::parse(scenario.config)?;
            prepare_application(&binding?, scenario.label.to_string(), config, cx).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_application_jdk_preserves_named_bindings_and_rejects_ambiguous_versions() -> Result<()>
    {
        use java_runtime::{JdkInstallation, JdkInventory, JdkSelection, JdkSource};
        let root = Path::new(util::path!("/jdks"));
        let installation = |home, major| JdkInstallation {
            home: root.join(home),
            major,
            architecture: "unknown".into(),
            source: JdkSource::Manual,
            vendor: String::new(),
            version: String::new(),
            os: None,
        };
        let mut inventory = JdkInventory::default();
        inventory.installations = vec![
            installation("a", 17),
            installation("b", 17),
            installation("c", 21),
        ];
        let mut selection = JdkSelection {
            home: Some(root.join("b")),
            language_level: Some(17),
            ..Default::default()
        };
        assert_eq!(
            application_jdk(&inventory, &selection, None)?.home,
            root.join("b")
        );
        assert_eq!(
            application_jdk(&inventory, &selection, Some(17))?.home,
            root.join("b")
        );
        assert_eq!(
            application_jdk(&inventory, &selection, Some(21))?.home,
            root.join("c")
        );
        assert!(application_jdk(&inventory, &selection, Some(25)).is_err());
        selection.home = Some(root.join("c"));
        assert!(application_jdk(&inventory, &selection, Some(17)).is_err());
        selection.language_level = Some(25);
        assert!(application_jdk(&inventory, &selection, None).is_err());
        Ok(())
    }

    #[test]
    fn java_application_uses_the_declared_module_for_both_launch_modes() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let output = temporary.path().canonicalize()?;
        let mut paths = Classpath {
            project_root: lsp::Uri::from_file_path(&output).ok().context("uri")?,
            classpaths: vec![output.clone()],
            modulepaths: Vec::new(),
        };
        assert_eq!(launch_module(&paths, &output)?, None);
        paths.classpaths.clear();
        paths.modulepaths.push(output.clone());
        assert!(launch_module(&paths, &output).is_err());
        let descriptor = output.join("module-info.class");
        std::fs::write(&descriptor, binary::test_class("p/App"))?;
        assert!(launch_module(&paths, &output).is_err());
        std::fs::write(&descriptor, binary::test_module("org.example.application"))?;
        let earlier = output.join("earlier");
        paths.modulepaths.insert(0, earlier.clone());
        let sources = vec![output.join("src/main/java")];
        let runtime = ApplicationPaths::compiled(paths, &output, sources.clone())?;
        let module_path = std::env::join_paths([&output, &earlier])?;
        assert_eq!(
            runtime.arguments("p.App")?,
            [
                std::ffi::OsString::from("--module-path"),
                module_path.clone(),
                "--module".into(),
                "org.example.application/p.App".into(),
            ]
        );
        let program = Program {
            executable: output.join("jdk/bin/java"),
            cwd: output.clone(),
            main: "p.App".into(),
            module: "workspace-name".into(),
            runtime,
            args: vec!["two words".into(), String::new()],
            vm_args: vec!["-ea".into()],
            env: Default::default(),
        };
        let configuration = program.debug_arguments(false);
        assert_eq!(configuration["mainClass"], "org.example.application/p.App");
        assert_eq!(configuration["projectName"], "workspace-name");
        assert_eq!(configuration["sourcePaths"], json!(sources));
        assert_eq!(configuration["modulePaths"], json!([output, earlier]));
        let listener =
            "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:5050";
        let debug = program.command(&json!({
            "kind": "integrated", "cwd": output, "args": [program.executable, listener]
        }))?;
        let run = program.jvm_command(None)?;
        let mut args = debug.get_args();
        assert_eq!(args.next(), Some(std::ffi::OsStr::new(listener)));
        assert!(args.eq(run.get_args()));
        assert!(run.get_args().eq([
            std::ffi::OsStr::new("-ea"),
            "--module-path".as_ref(),
            module_path.as_os_str(),
            "--module".as_ref(),
            "org.example.application/p.App".as_ref(),
            "two words".as_ref(),
            "".as_ref(),
        ]));
        Ok(())
    }

    #[test]
    fn java_application_requires_an_unambiguous_production_module() -> Result<()> {
        let root = Path::new(util::path!("/fixture"));
        let entry = |module: &str| MainClass {
            module: module.into(),
            main_class: "sample.Main".into(),
            path: root.join(module).join("src/sample/Main.java"),
        };
        let entries = [entry("api"), entry("core")];
        assert!(select_main(&entries, "sample.Main", None, None).is_err());
        assert!(select_main(&entries, "sample.Main", Some("other"), None).is_err());
        assert!(
            select_main(
                &entries,
                "sample.Main",
                Some("core"),
                Some(&root.join("api"))
            )
            .is_err()
        );
        assert_eq!(
            select_main(&entries, "sample.Main", Some("core"), None)?.module,
            "core"
        );
        Ok(())
    }
}
