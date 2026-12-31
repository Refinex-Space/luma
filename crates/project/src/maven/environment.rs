use super::{
    MavenStore, Operation, Request,
    runner::{self, MVN, WRAPPER, configured_path, local_file, read_regular},
};
use crate::java_runtime::{JdkInstallation, JdkRole, scan_jdks};
use collections::HashMap;
use gpui::App;
use quick_xml::{Reader, events::Event};
use settings::{JdkSettingsContent, MavenSettingsContent};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, PartialEq, Eq)]
pub struct PreviewInput {
    pub root: Arc<Path>,
    pub directory: PathBuf,
    revision: (u64, u64),
    pub config: MavenSettingsContent,
    pub java: JdkSettingsContent,
    pub excluded: Vec<PathBuf>,
    variables: HashMap<String, String>,
}

fn preview_variables(
    project: &crate::Project,
    root: &Arc<Path>,
    cx: &App,
) -> HashMap<String, String> {
    let cached = project
        .environment()
        .read(cx)
        .cached_local_environment(root.clone());
    [
        "MAVEN_HOME",
        "M2_HOME",
        "JAVA_HOME",
        "PATH",
        "MAVEN_USER_HOME",
        "MVNW_REPOURL",
    ]
    .into_iter()
    .filter_map(|key| {
        let value = cached?.get(key)?;
        // Only presence matters for deciding whether an offline Wrapper is usable.
        Some((
            key.to_owned(),
            if key == "MVNW_REPOURL" {
                String::new()
            } else {
                value.clone()
            },
        ))
    })
    .collect()
}

impl crate::Project {
    /// Inspect a known POM without creating a MavenStore. Initial discovery can
    /// schedule builds, so an unopened reactor must be previewable without it.
    pub fn maven_preview_input(
        &self,
        tree: crate::WorktreeId,
        directory: &Path,
        cx: &App,
    ) -> Option<PreviewInput> {
        let target = super::ReloadTarget::capture(self, tree, directory, cx).ok()?;
        if let Some(store) = self.maven_store() {
            let model = store.read(cx);
            if !model.enabled() || model.excluded(directory) || model.members.contains(directory) {
                return None;
            }
            if let Some(reactor) = model.get(directory) {
                if reactor.status == super::MavenStatus::Restricted || reactor.worktree != tree {
                    return None;
                }
                return model.reactor_preview(self, target.root, directory, cx);
            }
        }
        let mut config = super::user_config(cx);
        let local = super::project_options(tree, directory, &target.root, cx);
        super::apply_build_options(&mut config, &local);
        Some(PreviewInput {
            variables: preview_variables(self, &target.root, cx),
            root: target.root,
            directory: directory.to_owned(),
            config,
            java: crate::java_runtime::jdk_settings(cx),
            excluded: self.local_java_roots(cx),
            revision: (0, 0),
        })
    }
}

impl MavenStore {
    pub fn preview_input(&self, directory: &Path, cx: &mut App) -> Option<PreviewInput> {
        let tree = self.authorized_tree(directory, cx)?;
        let root = tree.read(cx).abs_path();
        let project = self.project.upgrade()?;
        self.reactor_preview(project.read(cx), root, directory, cx)
    }

    fn reactor_preview(
        &self,
        project: &crate::Project,
        root: Arc<Path>,
        directory: &Path,
        cx: &App,
    ) -> Option<PreviewInput> {
        let reactor = self.get(directory)?;
        let variables = preview_variables(project, &root, cx);
        let mut config = reactor.execution_config(&self.config);
        config.offline = Some(reactor.offline);
        Some(PreviewInput {
            root,
            directory: directory.into(),
            revision: (reactor.revision, reactor.environment_revision),
            config,
            java: self.java.clone(),
            excluded: project.local_java_roots(cx),
            variables,
        })
    }
}

#[derive(Clone)]
pub struct Installation {
    pub home: PathBuf,
    pub version: String,
    pub source: &'static str,
}

#[derive(Default)]
pub struct Preview {
    pub installations: Vec<Installation>,
    pub jdks: Vec<JdkInstallation>,
    pub paths: BTreeMap<&'static str, PathBuf>,
    pub errors: Vec<&'static str>,
    pub version: Option<String>,
    pub source: Option<&'static str>,
    pub config_options: Vec<String>,
    pub repository_source: &'static str,
}

fn variable(environment: &HashMap<String, String>, key: &str) -> Option<PathBuf> {
    environment
        .get(key)
        .map(PathBuf::from)
        .or_else(|| env::var_os(key).map(PathBuf::from))
}

pub(super) fn version(home: &Path) -> Option<String> {
    fs::read_dir(home.join("lib"))
        .ok()?
        .flatten()
        .take(512)
        .find_map(|entry| {
            let name = entry.file_name();
            let version = name
                .to_str()?
                .strip_prefix("maven-core-")?
                .strip_suffix(".jar")?;
            (runner::identifier(version) && version.starts_with(|ch: char| ch.is_ascii_digit()))
                .then(|| version.to_owned())
        })
}

fn bundled() -> Option<PathBuf> {
    let executable = env::current_exe().ok()?;
    let parent = executable.parent()?;
    let home = if cfg!(target_os = "macos") && parent.ends_with("MacOS") {
        parent.parent()?.join("Resources/maven")
    } else {
        parent.join("maven")
    };
    Some(home)
}

fn candidates(environment: &HashMap<String, String>) -> Vec<(PathBuf, &'static str)> {
    let mut result = Vec::new();
    for key in ["M2_HOME", "MAVEN_HOME"] {
        if let Some(home) = variable(environment, key).filter(|home| home.is_absolute()) {
            result.push((home.join("bin").join(MVN), key));
        }
    }
    if let Some(paths) = variable(environment, "PATH") {
        for path in env::split_paths(&paths)
            .filter(|path| path.is_absolute())
            .take(512)
        {
            result.push((path.join(MVN), "PATH"));
        }
    }
    if let Some(home) = bundled() {
        result.push((home.join("bin").join(MVN), "Bundled Maven"));
    }
    result
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

pub(super) fn installation_home(launcher: &Path) -> Option<PathBuf> {
    let home = launcher.parent()?.parent()?;
    // Homebrew's bin/mvn can be a shell shim; Maven's lib and conf live in libexec.
    let libexec = home.join("libexec");
    if executable(&libexec.join("bin").join(MVN))
        && version(&libexec).is_some()
        && version(home).is_none()
    {
        return Some(libexec);
    }
    Some(home.to_path_buf())
}

pub(super) fn system_launcher(
    environment: &HashMap<String, String>,
    excluded: &[PathBuf],
) -> Option<PathBuf> {
    candidates(environment)
        .into_iter()
        .find_map(|(path, source)| {
            if !executable(&path) {
                return None;
            }
            let path = path.canonicalize().ok()?;
            if excluded.iter().any(|root| path.starts_with(root)) {
                return None;
            }
            if source != "PATH" && version(&installation_home(&path)?).is_none() {
                return None;
            }
            Some(path)
        })
}

fn discover(input: &PreviewInput) -> Vec<Installation> {
    let mut paths = candidates(&input.variables);
    if let Some(home) = &input.config.home
        && let Ok(home) = configured_path(home)
    {
        paths.push((home.join("bin").join(MVN), "Custom"));
    }
    for home in input.config.installations.iter().flatten().take(128) {
        paths.push((home.join("bin").join(MVN), "Custom"));
    }
    for home in [
        "/opt/homebrew/opt/maven/libexec",
        "/usr/local/opt/maven/libexec",
        "/usr/share/maven",
        "/opt/maven",
    ] {
        if !cfg!(windows) {
            paths.push((Path::new(home).join("bin").join(MVN), "System"));
        }
    }
    for (base, source) in [
        (paths::home_dir().join(".sdkman/candidates/maven"), "SDKMAN"),
        (paths::home_dir().join("scoop/apps/maven"), "Scoop"),
        (
            PathBuf::from("C:/ProgramData/chocolatey/lib/maven/tools"),
            "Chocolatey",
        ),
    ] {
        if base.is_absolute()
            && let Ok(entries) = fs::read_dir(base)
        {
            for entry in entries.flatten().take(64) {
                paths.push((entry.path().join("bin").join(MVN), source));
            }
        }
    }
    let mut result = Vec::<Installation>::new();
    for (launcher, source) in paths {
        if !launcher.is_absolute() || !executable(&launcher) {
            continue;
        }
        let Ok(launcher) = launcher.canonicalize() else {
            continue;
        };
        let Some(home) = installation_home(&launcher) else {
            continue;
        };
        if input.excluded.iter().any(|root| launcher.starts_with(root))
            || result.iter().any(|item| item.home == home)
        {
            continue;
        }
        if let Some(version) = version(&home) {
            result.push(Installation {
                home,
                version,
                source,
            });
        }
    }
    result
}

#[derive(Default)]
struct ProjectConfig {
    paths: BTreeMap<&'static str, PathBuf>,
    options: Vec<String>,
}

pub(super) fn project_base<'a>(directory: &'a Path, root: &Path) -> anyhow::Result<&'a Path> {
    anyhow::ensure!(
        root.is_absolute() && directory.starts_with(root),
        "Invalid Maven project directory"
    );
    for parent in directory
        .ancestors()
        .take_while(|path| path.starts_with(root))
    {
        match parent.join(".mvn").symlink_metadata() {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_dir(),
                    "Linked or invalid Maven configuration directory"
                );
                return Ok(parent);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(directory)
}

fn project_config(directory: &Path, root: &Path) -> ProjectConfig {
    let mut config = ProjectConfig::default();
    let Ok(base) = project_base(directory, root) else {
        return config;
    };
    let file = base.join(".mvn/maven.config");
    let Ok(text) = local_file(&file, root).and_then(|_| read_regular(&file, 65536)) else {
        return config;
    };
    let mut args = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && !line.is_empty());
    while let Some(arg) = args.next() {
        if matches!(
            arg,
            "-o" | "--offline"
                | "-U"
                | "--update-snapshots"
                | "-N"
                | "--non-recursive"
                | "-e"
                | "--errors"
                | "-C"
                | "-c"
                | "-ff"
                | "-fae"
                | "-fn"
                | "-X"
                | "-q"
                | "-DskipTests"
                | "-DskipTests=true"
        ) {
            config.options.push(arg.to_owned());
            continue;
        }
        if let Some(threads) = arg
            .strip_prefix("-T")
            .or_else(|| arg.strip_prefix("--threads="))
            .or_else(|| (arg == "--threads").then_some(""))
        {
            let threads = if threads.is_empty() {
                args.next().unwrap_or_default()
            } else {
                threads
            };
            if valid_threads(threads) {
                config.options.push(format!("-T{threads}"));
            }
            continue;
        }
        let (flag, value) = arg.split_once('=').unwrap_or((arg, ""));
        let key = match flag {
            "-s" | "--settings" => "maven.settings",
            "-gs" | "--global-settings" => "maven.global_settings",
            "-t" | "--toolchains" => "maven.toolchains",
            "-gt" | "--global-toolchains" => "maven.global_toolchains",
            "-Dmaven.repo.local" => "maven.local_repository",
            _ => continue,
        };
        let value = if value.is_empty() && flag != "-Dmaven.repo.local" && !arg.contains('=') {
            args.next().unwrap_or_default()
        } else {
            value
        };
        if !value.is_empty() && !value.starts_with('-') && !value.chars().any(char::is_control) {
            config.paths.insert(key, directory.join(value));
            config.options.push(flag.to_owned());
        }
    }
    config
}

impl Request {
    pub(super) fn apply_project_offline(&mut self) {
        if !self.offline && self.config.use_maven_config != Some(false) {
            self.offline = project_config(&self.directory, &self.worktree)
                .options
                .iter()
                .any(|option| matches!(option.as_str(), "-o" | "--offline"));
        }
    }
}

pub fn valid_threads(value: &str) -> bool {
    if let Some(value) = value.strip_suffix('C') {
        let Some((whole, fraction)) = value.split_once('.') else {
            return !value.ends_with('C') && valid_threads(value);
        };
        !fraction.is_empty()
            && !whole.is_empty()
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit())
            && value
                .parse::<f32>()
                .is_ok_and(|number| number > 0.0 && number.is_finite())
    } else {
        value.bytes().all(|byte| byte.is_ascii_digit())
            && value.parse::<i32>().is_ok_and(|count| count > 0)
    }
}

fn repository_xml(file: &Path) -> anyhow::Result<Option<PathBuf>> {
    let text = read_regular(file, 2 * 1024 * 1024)?;
    let mut reader = Reader::from_str(&text);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0;
    let mut repository = None;
    let mut value = String::new();
    let mut reading = false;
    let mut closed = false;
    loop {
        match reader.read_event()? {
            Event::Start(tag) => {
                anyhow::ensure!(!closed && depth < 64 && !reading, "Invalid Maven settings");
                let name = tag.local_name();
                anyhow::ensure!(
                    depth > 0 || name.as_ref() == b"settings",
                    "Invalid Maven settings"
                );
                reading = depth == 1 && name.as_ref() == b"localRepository";
                depth += 1;
            }
            Event::End(_) => {
                depth -= 1;
                closed = depth == 0;
                if reading {
                    anyhow::ensure!(repository.is_none(), "Duplicate Maven repository");
                    let path = value
                        .trim()
                        .replace("${user.home}", &paths::home_dir().to_string_lossy());
                    if !path.is_empty() && !path.contains("${") {
                        repository = Some(configured_path(&path)?);
                    }
                    reading = false;
                }
            }
            Event::Text(text) if reading => value.push_str(&text.decode()?),
            Event::CData(text) if reading => value.push_str(&text.decode()?),
            Event::GeneralRef(reference) if reading => {
                let name = reference.decode()?;
                value.push_str(
                    quick_xml::escape::resolve_xml_entity(&name)
                        .ok_or_else(|| anyhow::anyhow!("Invalid Maven entity"))?,
                );
            }
            Event::DocType(_) => anyhow::bail!("Unsupported Maven settings doctype"),
            Event::Eof => break,
            _ => {}
        }
    }
    anyhow::ensure!(closed, "Incomplete Maven settings");
    Ok(repository)
}

impl Preview {
    pub(super) fn resolve_paths(
        &mut self,
        config: &MavenSettingsContent,
        directory: &Path,
        root: &Path,
        home: Option<&Path>,
    ) {
        let project = if config.use_maven_config != Some(false) {
            project_config(directory, root)
        } else {
            ProjectConfig::default()
        };
        self.config_options = project.options;
        let mut repository = None;
        let user = paths::home_dir().join(".m2");
        for (key, explicit, default, source) in [
            (
                "maven.settings",
                &config.settings,
                Some(user.join("settings.xml")),
                "User settings file",
            ),
            (
                "maven.global_settings",
                &config.global_settings,
                home.map(|home| home.join("conf/settings.xml")),
                "Global settings file",
            ),
            (
                "maven.toolchains",
                &config.toolchains,
                Some(user.join("toolchains.xml")),
                "",
            ),
            (
                "maven.global_toolchains",
                &config.global_toolchains,
                home.map(|home| home.join("conf/toolchains.xml")),
                "",
            ),
        ] {
            let custom = project.paths.get(key);
            let path = if let Some(value) = explicit {
                configured_path(value).ok()
            } else {
                custom.cloned().or(default)
            };
            let Some(path) = path else {
                if explicit.is_some() {
                    self.errors.push(key);
                }
                continue;
            };
            let from_project = explicit.is_none() && custom.is_some();
            if from_project && local_file(&path, root).is_err() {
                self.errors.push(key);
            } else if !path.is_file() {
                if explicit.is_some() || from_project || path.exists() {
                    self.errors.push(key);
                }
            } else if !source.is_empty() {
                match repository_xml(&path) {
                    Ok(Some(path)) if repository.is_none() => repository = Some((path, source)),
                    Err(_) => self.errors.push(key),
                    _ => {}
                }
            }
            self.paths.insert(key, path);
        }
        let key = "maven.local_repository";
        let (path, source) = if let Some(value) = &config.local_repository {
            (configured_path(value).unwrap_or_default(), "Override")
        } else if let Some(path) = project.paths.get(key) {
            (path.clone(), ".mvn/maven.config")
        } else {
            repository.unwrap_or_else(|| (user.join("repository"), "Default"))
        };
        if path.as_os_str().is_empty() || path.exists() && !path.is_dir() {
            self.errors.push(key);
        }
        self.paths.insert(key, path);
        self.repository_source = source;
    }
}

impl PreviewInput {
    pub fn system(
        config: MavenSettingsContent,
        java: JdkSettingsContent,
        excluded: Vec<PathBuf>,
    ) -> Self {
        Self {
            root: Path::new("").into(),
            directory: PathBuf::new(),
            config,
            java,
            excluded,
            revision: (0, 0),
            variables: HashMap::default(),
        }
    }

    pub fn inspect(self) -> Preview {
        let mut result = Preview {
            installations: discover(&self),
            jdks: scan_jdks(&self.java, &self.excluded).installations,
            ..Default::default()
        };
        let mut request = Request {
            worktree: self.root,
            directory: self.directory,
            offline: self.config.offline.unwrap_or(false),
            config: self.config,
            java: self.java,
            excluded_roots: self.excluded,
            profiles: Default::default(),
            operation: Operation::Import,
        };
        request.apply_project_offline();
        let launcher = if request.directory.as_os_str().is_empty() {
            request.installed_launcher(&self.variables)
        } else {
            request.launcher(&self.variables)
        };
        let mut home = None;
        match launcher {
            Ok((path, WRAPPER)) => {
                result.source = Some("Maven Wrapper");
                if let Some(base) = path.parent() {
                    let properties = base.join(".mvn/wrapper/maven-wrapper.properties");
                    if local_file(&properties, &request.worktree).is_ok()
                        && let Ok(text) = read_regular(&properties, 65536)
                    {
                        result.version = text.lines().find_map(|line| {
                            let url = line.trim().strip_prefix("distributionUrl=")?;
                            let name = url
                                .rsplit('/')
                                .next()?
                                .strip_prefix("apache-maven-")?
                                .strip_suffix("-bin.zip")?;
                            runner::identifier(name).then(|| name.to_owned())
                        });
                    }
                }
                result.paths.insert("maven.home", path);
            }
            Ok((path, label)) => {
                home = installation_home(&path);
                if let Some(home) = &home {
                    result.version = version(home);
                    result.source = Some(
                        result
                            .installations
                            .iter()
                            .find(|item| &item.home == home)
                            .map(|item| item.source)
                            .unwrap_or(label),
                    );
                    result.paths.insert("maven.home", home.clone());
                    if result.version.is_none() && request.config.home.is_some() {
                        result.errors.push("maven.home");
                    }
                }
            }
            Err(_) => result.errors.push("maven.home"),
        }
        result.resolve_paths(
            &request.config,
            &request.directory,
            &request.worktree,
            home.as_deref(),
        );
        for (key, role, fallback) in [
            (
                "maven.importer_java_home",
                JdkRole::MavenImporter,
                request.config.importer_java_home.as_deref(),
            ),
            (
                "maven.runner_java_home",
                JdkRole::MavenRunner,
                request.config.runner_java_home.as_deref(),
            ),
        ] {
            match request.selected_jdk(role, fallback) {
                Ok(Some(jdk)) => {
                    result.paths.insert(key, jdk.home);
                }
                Err(_) => result.errors.push(key),
                Ok(None) => {
                    if let Some(home) = variable(&self.variables, "JAVA_HOME").or_else(|| {
                        let paths = variable(&self.variables, "PATH")?;
                        let java = which::which_in("java", Some(paths), &request.directory)
                            .ok()?
                            .canonicalize()
                            .ok()?;
                        Some(java.parent()?.parent()?.to_path_buf())
                    }) {
                        if !home
                            .join("bin")
                            .join(format!("java{}", env::consts::EXE_SUFFIX))
                            .is_file()
                        {
                            result.errors.push(key);
                        }
                        result.paths.insert(key, home);
                    }
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn maven_repository_precedence_and_private_xml() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        fs::create_dir_all(root.join(".mvn"))?;
        let user = root.join("user.xml");
        let global = root.join("global.xml");
        let alternate = root.join("alternate.xml");
        let xml = |name| {
            format!(
                "<settings><servers><server><localRepository>wrong</localRepository></server></servers><localRepository>${{user.home}}/{name}</localRepository></settings>"
            )
        };
        fs::write(&user, xml("user"))?;
        fs::write(&global, xml("global"))?;
        fs::write(&alternate, xml("alternate"))?;
        let file = root.join(".mvn/maven.config");
        fs::write(
            &file,
            "# settings\n-s\nalternate.xml\n-Dmaven.repo.local=cache\n-o\n-T1.5C\n-Dprivate=hidden\n",
        )?;
        let mut config = MavenSettingsContent {
            global_settings: Some(global.display().to_string()),
            local_repository: Some(root.join("manual").display().to_string()),
            ..Default::default()
        };
        let resolve = |config: &MavenSettingsContent| {
            let mut preview = Preview::default();
            preview.resolve_paths(config, &root, &root, None);
            preview
        };
        let repo =
            |config: &MavenSettingsContent| resolve(config).paths.remove("maven.local_repository");
        assert_eq!(repo(&config), Some(root.join("manual")));
        config.local_repository = None;
        assert_eq!(repo(&config), Some(root.join("cache")));
        assert_eq!(
            resolve(&config).config_options,
            ["-s", "-Dmaven.repo.local", "-o", "-T1.5C"]
        );
        fs::write(&file, "--settings=alternate.xml\n")?;
        assert_eq!(repo(&config), Some(paths::home_dir().join("alternate")));
        config.settings = Some(user.display().to_string());
        assert_eq!(repo(&config), Some(paths::home_dir().join("user")));
        fs::write(&user, "<settings/>")?;
        assert_eq!(repo(&config), Some(paths::home_dir().join("global")));
        config.use_maven_config = Some(false);
        assert!(resolve(&config).config_options.is_empty());
        fs::write(
            &global,
            "<!DOCTYPE settings SYSTEM 'file:///invalid'><settings/>",
        )?;
        assert!(repository_xml(&global).is_err());
        assert_eq!(resolve(&config).errors, ["maven.global_settings"]);
        assert_eq!(
            repo(&config),
            Some(paths::home_dir().join(".m2/repository"))
        );
        Ok(())
    }

    #[test]
    fn maven_threads_are_one_positive_count() {
        for value in ["4", "1C", "1.5C", "0.5C"] {
            assert!(valid_threads(value));
        }
        for value in [
            "", "0", "0C", "0.0C", "1CC", "1.5", "-1", "1 -X", "1e2C", "NaNC", "2.3.4C",
        ] {
            assert!(!valid_threads(value), "{value}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn maven_home_discovery_deduplicates_and_never_launches_scripts() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let mut input = PreviewInput::system(Default::default(), Default::default(), Vec::new());
        for (name, key) in [("3.9.12", "M2_HOME"), ("4.0.0-rc-4", "MAVEN_HOME")] {
            let home = root.join(name);
            fs::create_dir_all(home.join("bin"))?;
            fs::create_dir_all(home.join("lib"))?;
            let script = home.join("bin/mvn");
            fs::write(
                &script,
                format!("#!/bin/sh\ntouch '{}'\n", root.join("launched").display()),
            )?;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
            fs::write(home.join(format!("lib/maven-core-{name}.jar")), [])?;
            input
                .variables
                .insert(key.into(), home.display().to_string());
        }
        input
            .variables
            .insert("PATH".into(), root.join("3.9.12/bin").display().to_string());
        let items = discover(&input);
        assert_eq!(
            items
                .iter()
                .filter(|item| item.home.starts_with(&root))
                .count(),
            2
        );
        assert_eq!(
            system_launcher(&input.variables, &[]),
            Some(root.join("3.9.12/bin/mvn"))
        );
        assert_eq!(
            system_launcher(&input.variables, &[root.join("3.9.12")]),
            Some(root.join("4.0.0-rc-4/bin/mvn"))
        );
        let prefix = root.join("brew");
        fs::create_dir_all(prefix.join("bin"))?;
        fs::copy(root.join("3.9.12/bin/mvn"), prefix.join("bin/mvn"))?;
        fs::rename(root.join("3.9.12"), prefix.join("libexec"))?;
        input.config.home = Some(prefix.display().to_string());
        let preview = input.inspect();
        assert_eq!(preview.version.as_deref(), Some("3.9.12"));
        assert_eq!(
            preview.paths.get("maven.global_settings"),
            Some(&prefix.join("libexec/conf/settings.xml"))
        );
        assert!(
            preview
                .installations
                .iter()
                .any(|item| item.home == prefix.join("libexec"))
        );
        assert!(!root.join("launched").exists());
        Ok(())
    }
}
