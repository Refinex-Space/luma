use super::{BootMode, Launch};
use crate::{
    Project, WorktreeId,
    java_runtime::{JdkRole, check_compatibility, inspect_jdk},
    maven::BootRequest,
    trusted_worktrees::TrustedWorktrees,
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use collections::HashMap;
use futures::future::Shared;
use gpui::{Context, Task};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use tempfile::TempDir;

pub(super) struct BuildCommand {
    pub command: Command,
    pub guard: Option<TempDir>,
}

pub(super) struct Builder {
    root: Arc<Path>,
    module: PathBuf,
    excluded_roots: Vec<PathBuf>,
    environment: Shared<Task<Option<HashMap<String, String>>>>,
    maven: Option<BootRequest>,
    gradle: crate::gradle::Selection,
}

impl Builder {
    pub(super) fn new(
        project: &mut Project,
        tree: WorktreeId,
        module: &Path,
        mode: BootMode,
        cx: &mut Context<Project>,
    ) -> Result<Self> {
        let worktree = project
            .worktree_for_id(tree, cx)
            .context("Spring Boot worktree closed")?;
        let root = worktree.read(cx).abs_path();
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?;
        // Build tools evaluate sibling modules and their plugins before selecting
        // the application. A restricted nested worktree must not be loaded that way.
        let nested = project
            .visible_worktrees(cx)
            .filter_map(|other| {
                let other = other.read(cx);
                (other.id() != tree && other.abs_path().starts_with(&root)).then_some(other.id())
            })
            .collect::<Vec<_>>();
        let store = project.worktree_store();
        ensure!(
            project.is_local()
                && !project.is_shared()
                && worktree.read(cx).is_local()
                && worktree.read(cx).is_visible()
                && !worktree.read(cx).is_single_file()
                && module.starts_with(&root)
                && trust.update(cx, |trust, cx| {
                    trust.can_trust(&store, tree, cx)
                        && nested.into_iter().all(|id| trust.can_trust(&store, id, cx))
                }),
            "Spring Boot builds require a local, trusted, unshared worktree"
        );
        let excluded_roots = project.local_java_roots(cx);
        let maven = match mode {
            BootMode::Maven => Some(project.maven(cx).read(cx).boot_request(
                tree,
                root.clone(),
                module,
                excluded_roots.clone(),
            )?),
            BootMode::Gradle => None,
            BootMode::Java => bail!("Java mode does not use a build tool"),
        };
        let gradle = if mode == BootMode::Gradle {
            let build_root = project
                .gradle_project_for_path(module)
                .filter(|model| project.gradle_is_current(model, cx))
                .map_or(root.as_ref(), |model| model.root.as_path());
            crate::gradle::Selection::new(&root, build_root, cx)
        } else {
            Default::default()
        };
        let environment = project.environment().update(cx, |environment, cx| {
            environment.worktree_environment(worktree, cx)
        });
        Ok(Self {
            root,
            module: module.to_owned(),
            excluded_roots,
            environment,
            maven,
            gradle,
        })
    }

    pub(super) async fn command(self, launch: &Launch, jdwp: Option<&str>) -> Result<BuildCommand> {
        let environment = self.environment.await.unwrap_or_default();
        let root = self.root.canonicalize()?;
        let module = self.module.canonicalize()?;
        ensure!(
            launch.root.canonicalize()? == root
                && launch.module.canonicalize()? == module
                && module.is_dir()
                && module.starts_with(&root)
                && launch.cwd.is_dir()
                && launch.cwd.canonicalize()?.starts_with(&root),
            "Spring Boot build directory changed or escaped the worktree"
        );
        let home = launch
            .java
            .ancestors()
            .nth(2)
            .context("Missing Spring Boot JDK")?;
        let jdk = inspect_jdk(home, &self.excluded_roots)?;
        check_compatibility(&jdk, JdkRole::Run, None)?;
        ensure!(
            jdk.home
                .join(format!("bin/java{}", env::consts::EXE_SUFFIX))
                == launch.java,
            "Invalid Spring Boot Java executable"
        );
        for key in launch.env.keys() {
            let name = key.to_ascii_uppercase();
            ensure!(
                !name.starts_with("MVNW_")
                    && !matches!(
                        name.as_str(),
                        "JAVA_OPTS"
                            | "JAVACMD"
                            | "M2_HOME"
                            | "MAVEN_BASEDIR"
                            | "LUMA_BOOT_REQUEST"
                            | "LUMA_BOOT_JAVA_HOME"
                    ),
                "Reserved Spring Boot build environment variable"
            );
        }

        let mut vm = launch
            .vm_args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        vm.extend(jdwp);
        let mut build = if let Some(maven) = self.maven {
            for ancestor in module.ancestors().take_while(|dir| dir.starts_with(&root)) {
                for name in [
                    ".mvn/maven.config",
                    ".mvn/jvm.config",
                    ".mvn/extensions.xml",
                    ".mvn/wrapper/maven-wrapper.properties",
                    ".mvn/wrapper/maven-wrapper.jar",
                ] {
                    project_file(&ancestor.join(name), &root)?;
                }
            }
            let (mut command, guard) = maven.command(&self.module, &jdk.home, &environment)?;
            command
                .envs(&launch.env)
                .arg(format!("-Dspring-boot.run.main-class={}", launch.main))
                .arg(format!(
                    "-Dspring-boot.run.workingDirectory={}",
                    launch
                        .cwd
                        .to_str()
                        .context("Invalid Maven working directory")?
                ))
                .arg(format!(
                    "-Dspring-boot.run.jvmArguments={}",
                    maven_arguments(vm)?
                ));
            if !launch.args.is_empty() {
                command.arg(format!(
                    "-Dspring-boot.run.arguments={}",
                    maven_arguments(launch.args.iter().map(String::as_str))?
                ));
            }
            BuildCommand { command, guard }
        } else {
            let mut environment = environment;
            if let Some(home) = self.gradle.installation {
                environment.insert(
                    "GRADLE_HOME".into(),
                    home.to_str()
                        .context("Invalid Gradle installation")?
                        .to_owned(),
                );
            }
            let launcher = gradle_launcher(&root, &module, &environment, &self.excluded_roots)?;
            let mut command = util::command::new_std_command(launcher);
            command.current_dir(&module).envs(&environment);
            let configured = self.gradle.launcher.is_some();
            let java_home = self
                .gradle
                .launcher
                .map(PathBuf::into_os_string)
                .or_else(|| environment.get("JAVA_HOME").map(OsString::from))
                .or_else(|| env::var_os("JAVA_HOME"));
            if let Some(home) = java_home {
                let runner = inspect_jdk(Path::new(&home), &self.excluded_roots)
                    .context("Invalid Gradle JAVA_HOME")?;
                check_compatibility(&runner, JdkRole::Gradle, None)?;
                if configured {
                    let mut argument = OsString::from("-Dorg.gradle.java.home=");
                    argument.push(&runner.home);
                    command.arg(argument);
                }
                command.env("JAVA_HOME", runner.home);
            } else {
                command.env("JAVA_HOME", &jdk.home);
            }
            let mut directory = tempfile::Builder::new();
            directory.prefix("luma-boot-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                directory.permissions(fs::Permissions::from_mode(0o700));
            }
            let guard = directory.tempdir()?;
            let script = guard.path().join("boot.gradle");
            fs::write(&script, INIT_SCRIPT)?;
            let request = serde_json::json!({
                "root": root.to_str().context("Invalid Gradle worktree path")?,
                "module": module.to_str().context("Invalid Gradle module path")?,
                "cwd": launch.cwd.to_str().context("Invalid Gradle working directory")?,
                "java": launch.java.to_str().context("Invalid Gradle JDK path")?,
                "major": jdk.major,
                "main": launch.main,
                "vm": vm,
                "args": launch.args,
                "env": launch.env,
            });
            command
                .env("LUMA_BOOT_REQUEST", request.to_string())
                .env("LUMA_BOOT_JAVA_HOME", &jdk.home)
                .args([
                    "--no-daemon",
                    "--no-configuration-cache",
                    "--no-scan",
                    "-Porg.gradle.java.installations.fromEnv=LUMA_BOOT_JAVA_HOME",
                    "--console=plain",
                    "--init-script",
                ])
                .arg(script)
                .arg("bootRun");
            BuildCommand {
                command,
                guard: Some(guard),
            }
        };
        for key in [
            "JAVA_TOOL_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "_JAVA_OPTIONS",
            "CLASSPATH",
        ] {
            build.command.env_remove(key);
        }
        #[cfg(windows)]
        ensure!(
            build
                .command
                .get_args()
                .chain(std::iter::once(build.command.get_program()))
                .all(|arg| {
                    arg.to_str().is_some_and(|text| {
                        !text.contains(['%', '!', '"', '&', '|', '^', '<', '>', '\r', '\n'])
                    })
                }),
            "Unsupported character in Spring Boot batch arguments"
        );
        Ok(build)
    }
}

fn project_file(path: &Path, root: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && path.canonicalize()?.starts_with(root),
                "Build files and wrappers must stay inside the trusted worktree"
            );
            Ok(true)
        }
    }
}

// The Maven plugin uses Plexus translateCommandline even when Maven is launched
// without a shell. Adjacent quoted segments represent a literal apostrophe.
fn maven_arguments<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let mut encoded = Vec::new();
    for value in values {
        ensure!(
            !value.trim().is_empty()
                && !value.chars().any(char::is_control)
                && !value.contains("${"),
            "Maven cannot preserve this argument. Use Java mode"
        );
        encoded.push(format!("'{}'", value.replace('\'', "'\"'\"'")));
    }
    Ok(encoded.join(" "))
}

fn gradle_launcher(
    root: &Path,
    module: &Path,
    environment: &HashMap<String, String>,
    excluded_roots: &[PathBuf],
) -> Result<PathBuf> {
    let mut wrapper = None;
    let mut project_found = false;
    for directory in module.ancestors().take_while(|dir| dir.starts_with(root)) {
        let settings = project_file(&directory.join("settings.gradle"), root)?;
        let settings = project_file(&directory.join("settings.gradle.kts"), root)? || settings;
        let build = project_file(&directory.join("build.gradle"), root)?;
        let build = project_file(&directory.join("build.gradle.kts"), root)? || build;
        project_file(&directory.join("gradle.properties"), root)?;
        project_found |= settings || directory == module && build;
        if wrapper.is_none() {
            let script = directory.join(if cfg!(windows) {
                "gradlew.bat"
            } else {
                "gradlew"
            });
            let present = project_file(&script, root)?;
            let jar = project_file(&directory.join("gradle/wrapper/gradle-wrapper.jar"), root)?;
            let properties = project_file(
                &directory.join("gradle/wrapper/gradle-wrapper.properties"),
                root,
            )?;
            ensure!(
                present == jar && present == properties,
                "Incomplete Gradle Wrapper in the selected worktree"
            );
            if present {
                wrapper = Some(script);
            }
        }
        if settings {
            break;
        }
    }
    ensure!(project_found, "Missing Gradle project in this worktree");
    if let Some(wrapper) = wrapper {
        return Ok(wrapper);
    }
    let name = if cfg!(windows) {
        "gradle.bat"
    } else {
        "gradle"
    };
    let home = environment
        .get("GRADLE_HOME")
        .map(OsString::from)
        .or_else(|| env::var_os("GRADLE_HOME"));
    let program = if let Some(home) = home {
        let home = PathBuf::from(home);
        ensure!(home.is_absolute(), "Gradle home must be an absolute path");
        home.join("bin").join(name)
    } else {
        let paths = environment
            .get("PATH")
            .map(OsString::from)
            .or_else(|| env::var_os("PATH"));
        which::which_in(name, paths, module)
            .map_err(|_| anyhow!("Install Gradle or add a Gradle Wrapper"))?
    };
    let program = program
        .canonicalize()
        .context("Invalid Gradle installation")?;
    ensure!(
        program.is_file()
            && !program.starts_with(root)
            && !excluded_roots
                .iter()
                .any(|path| program
                    .starts_with(path.canonicalize().unwrap_or_else(|_| path.clone()))),
        "Choose a Gradle installation outside the project"
    );
    Ok(program)
}

// Use Gradle's actual project path, including renamed subprojects. The temporary
// script is constant so Gradle's script cache never receives launch data as code.
const INIT_SCRIPT: &str = r#"if (gradle.parent == null) {
    def request = new groovy.json.JsonSlurper().parseText(System.getenv('LUMA_BOOT_REQUEST'))
    gradle.beforeSettings { settings ->
        if (!settings.settingsDir.canonicalFile.toPath().startsWith(new File(request.root).canonicalFile.toPath())) {
            throw new GradleException('Gradle settings are outside the trusted worktree')
        }
    }
    gradle.projectsEvaluated {
        def projects = gradle.rootProject.allprojects.findAll {
            it.projectDir.canonicalFile == new File(request.module).canonicalFile
        }
        if (projects.size() != 1 || !projects.first().pluginManager.hasPlugin('org.springframework.boot')) {
            throw new GradleException('Expected one Spring Boot project at the selected module directory')
        }
        def boot = projects.first().tasks.named('bootRun', JavaExec).get()
        gradle.startParameter.setTaskNames([boot.path])
        boot.mainClass.set(request.main)
        boot.workingDir(request.cwd)
        boot.executable(request.java)
        def tools = projects.first().extensions.getByType(org.gradle.jvm.toolchain.JavaToolchainService)
        boot.javaLauncher.set(tools.launcherFor {
            languageVersion.set(org.gradle.jvm.toolchain.JavaLanguageVersion.of(request.major))
        })
        if (boot.javaLauncher.get().executablePath.asFile.canonicalFile != new File(request.java).canonicalFile) {
            throw new GradleException('Gradle selected a different Spring Boot JDK')
        }
        boot.jvmArgs(request.vm)
        boot.args(request.args)
        boot.environment.remove('LUMA_BOOT_REQUEST')
        boot.environment.remove('LUMA_BOOT_JAVA_HOME')
        boot.environment('JAVA_HOME', new File(request.java).parentFile.parentFile.absolutePath)
        boot.environment(request.env)
    }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_runtime::tests::jdk;
    use futures::FutureExt as _;

    #[test]
    fn maven_preserves_plexus_arguments_and_rejects_lossy_or_interpolated_values() -> Result<()> {
        assert_eq!(
            maven_arguments([
                "-Dname=two words",
                "--quote=foo's \"bar\"",
                "--literal=$(echo)"
            ])?,
            r#"'-Dname=two words' '--quote=foo'"'"'s "bar"' '--literal=$(echo)'"#
        );
        for value in ["", " ", "a\tb", "a\nb", "a\0b", "${env.UNKNOWN}"] {
            assert!(maven_arguments([value]).is_err());
        }
        Ok(())
    }

    #[test]
    fn gradle_uses_a_private_constant_script_and_preserves_argument_boundaries() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let base = folder.path().canonicalize()?;
        let root = base.join("project");
        let module = root.join("nested app");
        fs::create_dir_all(&module)?;
        fs::create_dir_all(root.join("gradle/wrapper"))?;
        fs::write(root.join("settings.gradle.kts"), [])?;
        fs::write(root.join("gradle/wrapper/gradle-wrapper.jar"), [])?;
        fs::write(root.join("gradle/wrapper/gradle-wrapper.properties"), [])?;
        let wrapper = root.join(if cfg!(windows) {
            "gradlew.bat"
        } else {
            "gradlew"
        });
        fs::write(&wrapper, [])?;
        let runner = jdk(&base.join("build-jdk"), "17.0.18")?;
        let runtime = jdk(&base.join("app-jdk"), "21.0.10")?;
        let mut environment = HashMap::default();
        environment.insert(
            "JAVA_HOME".to_owned(),
            runner.to_string_lossy().into_owned(),
        );
        environment.insert("JAVA_TOOL_OPTIONS".to_owned(), "ignored".to_owned());
        let builder = || Builder {
            root: root.clone().into(),
            module: module.clone(),
            excluded_roots: vec![root.clone()],
            environment: Task::ready(Some(environment.clone())).shared(),
            maven: None,
            gradle: Default::default(),
        };
        let mut launch = Launch {
            root: root.clone(),
            module: module.clone(),
            main: "demo.App".into(),
            java: runtime.join(format!("bin/java{}", env::consts::EXE_SUFFIX)),
            cwd: root.clone(),
            env: [("EXAMPLE".to_owned(), "runtime only".to_owned())].into(),
            vm_args: vec![
                "-Dspring.profiles.active=dev,local".into(),
                "-Dluma.boot.run=test".into(),
            ],
            args: vec!["--server.port=0".into(), "two words and 'quotes'".into()],
        };
        let agent = "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:1234";
        let BuildCommand { command, guard } =
            smol::block_on(builder().command(&launch, Some(agent)))?;
        assert_eq!(command.get_program(), wrapper.as_os_str());
        assert_eq!(command.get_current_dir(), Some(module.as_path()));
        let args = command.get_args().collect::<Vec<_>>();
        assert!(args.iter().any(|value| *value == "--no-daemon"));
        assert!(args.iter().any(|value| *value == "bootRun"));
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_string_lossy().contains("runtime only"))
        );
        let value = |name: &str| {
            command
                .get_envs()
                .find_map(|(key, value)| (key == name).then_some(value).flatten())
        };
        assert_eq!(value("JAVA_HOME"), Some(runner.as_os_str()));
        assert_eq!(value("LUMA_BOOT_JAVA_HOME"), Some(runtime.as_os_str()));
        assert!(value("JAVA_TOOL_OPTIONS").is_none());
        let data: serde_json::Value = serde_json::from_str(
            value("LUMA_BOOT_REQUEST")
                .and_then(|value| value.to_str())
                .context("Missing launch payload")?,
        )?;
        assert_eq!(data["args"], serde_json::json!(launch.args));
        assert_eq!(data["env"]["EXAMPLE"], "runtime only");
        assert_eq!(
            data["vm"],
            serde_json::json!([
                "-Dspring.profiles.active=dev,local",
                "-Dluma.boot.run=test",
                agent
            ])
        );
        assert_eq!(data["major"], 21);
        let script = guard
            .as_ref()
            .context("Missing script guard")?
            .path()
            .join("boot.gradle");
        assert_eq!(fs::read_to_string(&script)?, INIT_SCRIPT);
        drop(guard);
        assert!(!script.exists());
        let mut configured = builder();
        let selected = jdk(&base.join("configured-gradle"), "25.0.1")?;
        configured.gradle.launcher = Some(selected.clone());
        let explicit = smol::block_on(configured.command(&launch, None))?;
        for (name, home) in [("JAVA_HOME", &selected), ("LUMA_BOOT_JAVA_HOME", &runtime)] {
            assert!(
                explicit
                    .command
                    .get_envs()
                    .any(|(key, value)| key == name && value == Some(home.as_os_str()))
            );
        }
        assert!(explicit.command.get_args().any(|arg|arg==format!("-Dorg.gradle.java.home={}",selected.display()).as_str()));
        launch.cwd = base;
        assert!(smol::block_on(builder().command(&launch, None)).is_err());
        launch.cwd = root.clone();
        launch.java = runner.join("bin/javac");
        assert!(smol::block_on(builder().command(&launch, None)).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gradle_rejects_partial_linked_and_project_local_installations() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path().canonicalize()?;
        fs::write(root.join("build.gradle"), [])?;
        fs::create_dir_all(root.join("fake/bin"))?;
        fs::write(root.join("fake/bin/gradle"), [])?;
        let mut environment = HashMap::default();
        environment.insert(
            "GRADLE_HOME".into(),
            root.join("fake").display().to_string(),
        );
        let launcher = || gradle_launcher(&root, &root, &environment, std::slice::from_ref(&root));
        assert!(launcher().is_err());
        fs::create_dir_all(root.join("gradle/wrapper"))?;
        fs::write(root.join("gradle/wrapper/gradle-wrapper.properties"), [])?;
        assert!(launcher().is_err());
        fs::write(root.join("gradle/wrapper/gradle-wrapper.jar"), [])?;
        std::os::unix::fs::symlink("/bin/false", root.join("gradlew"))?;
        assert!(launcher().is_err());
        Ok(())
    }
}
