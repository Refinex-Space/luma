use super::{MavenStore, Operation, Request, archive, runner};
use crate::{WorktreeId, java_runtime::JdkRole};
use anyhow::{Context as _, Result, bail, ensure};
use collections::HashMap;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use tempfile::TempDir;

pub(crate) struct BootRequest(Request);

impl MavenStore {
    pub(crate) fn boot_request(
        &self,
        tree: WorktreeId,
        root: Arc<Path>,
        module: &Path,
        excluded_roots: Vec<PathBuf>,
    ) -> Result<BootRequest> {
        ensure!(
            self.enabled
                && !self.closed
                && self.get(module).is_some_and(|item| item.worktree == tree),
            "Sync this worktree in Maven before running Spring Boot"
        );
        let mut matches = self.roots().filter_map(|reactor| {
            if reactor.worktree != tree
                || reactor.stale
                || self.running() == Some(reactor.directory.as_path())
                || !module.starts_with(&reactor.directory)
                || self
                    .resumed_roots
                    .as_ref()
                    .is_some_and(|roots| !roots.contains(&reactor.directory))
            {
                return None;
            }
            let model = reactor.model.as_ref()?;
            let entry = model
                .modules
                .iter()
                .find(|entry| entry.directory() == Some(module))?;
            Some((reactor, model, entry))
        });
        let (reactor, model, entry) = matches
            .next()
            .context("Sync the Maven reactor before running Spring Boot")?;
        ensure!(
            matches.next().is_none()
                && model
                    .modules
                    .iter()
                    .filter(|other| {
                        other.directory() == Some(module)
                            || other.group_id == entry.group_id
                                && other.artifact_id == entry.artifact_id
                    })
                    .count()
                    == 1
                && runner::identifier(&entry.group_id)
                && runner::identifier(&entry.artifact_id),
            "Ambiguous Maven application module"
        );
        ensure!(
            entry.plugins.iter().any(|plugin| {
                plugin
                    .coordinate
                    .strip_prefix("org.springframework.boot:spring-boot-maven-plugin")
                    .is_some_and(|version| version.is_empty() || version.starts_with(':'))
            }),
            "The module needs spring-boot-maven-plugin. Sync Maven or use Java mode"
        );
        Ok(BootRequest(Request {
            worktree: root,
            directory: reactor.directory.clone(),
            config: self.config.clone(),
            java: self.java.clone(),
            excluded_roots,
            offline: reactor.offline,
            profiles: reactor.profiles.clone(),
            operation: Operation::Run {
                module: Some(format!("{}:{}", entry.group_id, entry.artifact_id)),
                goals: vec!["spring-boot:run".into()],
            },
        }))
    }
}

impl BootRequest {
    pub(crate) fn command(
        mut self,
        module: &Path,
        java_home: &Path,
        environment: &HashMap<String, String>,
    ) -> Result<(Command, Option<TempDir>)> {
        let request = &mut self.0;
        let directory = archive::module_directory(&request.directory, module)?;
        ensure!(
            directory.regular_file("pom.xml")?.is_some(),
            "Missing Spring Boot module POM"
        );
        // The plugin looks up a selected Maven toolchain first, then the runner VM.
        // No supported run parameter selects a third JVM independently of those two.
        if request.config.runner_java_home.is_none() {
            request.config.runner_java_home = Some(
                java_home
                    .to_str()
                    .context("Invalid Spring Boot JDK")?
                    .to_owned(),
            );
        }
        if let Some(toolchain) = request.selected_jdk(JdkRole::MavenToolchain, None)? {
            ensure!(
                toolchain.home == java_home,
                "Maven toolchain and Spring Boot JDK differ. Align them or use Java mode"
            );
        }
        let guard = request
            .toolchains()?
            .map(|file| -> Result<TempDir> {
                let mut builder = tempfile::Builder::new();
                builder.prefix("luma-boot-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                let directory = builder.tempdir()?;
                file.persist_noclobber(directory.path().join("toolchains.xml"))?;
                Ok(directory)
            })
            .transpose()?;
        let toolchains = guard.as_ref().map(|dir| dir.path().join("toolchains.xml"));
        let (mut command, launcher) = request.command(environment, toolchains.as_deref())?;
        let executable = Path::new(command.get_program()).canonicalize()?;
        if !matches!(launcher, "mvnw" | "mvnw.cmd") {
            ensure!(
                !request.excluded_roots.iter().any(|root| executable
                    .starts_with(root.canonicalize().unwrap_or_else(|_| root.clone()))),
                "The Maven installation must be outside all worktrees"
            );
        }
        // Maven normally walks up to the filesystem root to load .mvn/jvm.config.
        let mut base = request.directory.as_path();
        for parent in request
            .directory
            .ancestors()
            .take_while(|directory| directory.starts_with(&request.worktree))
        {
            match parent.join(".mvn").symlink_metadata() {
                Ok(metadata) => {
                    ensure!(metadata.is_dir(), "Linked Maven configuration directory");
                    base = parent;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
        command.env("MAVEN_BASEDIR", base);
        ensure!(
            command
                .get_envs()
                .any(|(key, value)| key == "JAVA_HOME" && value == Some(java_home.as_os_str())),
            "Maven runner and Spring Boot JDK differ. Align them or use Java mode"
        );
        let Operation::Run {
            module: Some(selector),
            goals,
        } = &request.operation
        else {
            bail!("Missing Maven application module")
        };
        // With -am Maven would also try to start the parent and every upstream library.
        command.args(["-pl", selector]).args(goals);
        Ok((command, guard))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::java_runtime::tests::jdk;
    use std::fs;

    #[test]
    fn boot_preserves_maven_settings_and_rejects_runner_and_toolchain_conflicts() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let base = temporary.path().canonicalize()?;
        let root = base.join("reactor");
        let module = root.join("app");
        let home = base.join("maven");
        let config = base.join("settings.xml");
        fs::create_dir_all(&module)?;
        fs::create_dir_all(home.join("bin"))?;
        fs::write(root.join("pom.xml"), [])?;
        fs::write(module.join("pom.xml"), [])?;
        fs::write(home.join("bin/mvn"), [])?;
        fs::write(&config, [])?;
        let selected = jdk(&base.join("selected"), "17")?;
        let other = jdk(&base.join("other"), "21")?;
        let request = || {
            let mut config_settings = settings::MavenSettingsContent::default();
            config_settings.home = Some(home.to_string_lossy().into_owned());
            config_settings.settings = Some(config.to_string_lossy().into_owned());
            config_settings.local_repository = Some(base.join("repo").display().to_string());
            BootRequest(Request {
                worktree: root.clone().into(),
                directory: root.clone(),
                excluded_roots: vec![root.clone()],
                config: config_settings,
                java: Default::default(),
                offline: true,
                profiles: [("ci".to_owned(), false), ("dev".to_owned(), true)].into(),
                operation: Operation::Run {
                    module: Some("example:app".into()),
                    goals: vec!["spring-boot:run".into()],
                },
            })
        };
        let mut build = request();
        build
            .0
            .java
            .assign(&root, None, "maven_toolchain", None, Some(&selected))?;
        let environment = HashMap::default();
        let (command, guard) = build.command(&module, &selected, &environment)?;
        assert_eq!(command.get_program(), home.join("bin/mvn").as_os_str());
        assert_eq!(command.get_current_dir(), Some(root.as_path()));
        let arguments = command
            .get_args()
            .filter_map(|arg| arg.to_str())
            .collect::<Vec<_>>();
        assert!(arguments.ends_with(&["-pl", "example:app", "spring-boot:run"]));
        assert!(!arguments.contains(&"-am"));
        assert!(arguments.contains(&"-o") && arguments.contains(&"-P!ci,dev"));
        assert!(arguments.contains(&config.to_str().context("settings path")?));
        assert!(
            arguments
                .contains(&format!("-Dmaven.repo.local={}", base.join("repo").display()).as_str())
        );
        let xml = guard
            .as_ref()
            .context("Missing Maven toolchain")?
            .path()
            .join("toolchains.xml");
        assert!(xml.is_file());
        drop(guard);
        assert!(!xml.exists());
        for role in ["maven_runner", "maven_toolchain"] {
            let mut build = request();
            build.0.java.assign(&root, None, role, None, Some(&other))?;
            assert!(build.command(&module, &selected, &environment).is_err());
        }
        Ok(())
    }
}
