use super::major;
use anyhow::{Context as _, Result, ensure};
use gpui::App;
use settings::{JdkProjectSettings, JdkSettingsContent, SettingsFile, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read as _,
    path::{Path, PathBuf},
};
use util::paths::SanitizedPath;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdkSource {
    Manual,
    Managed,
    Bundled,
    Environment,
    System,
    Configured,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JdkInstallation {
    pub home: PathBuf,
    pub major: u32,
    pub version: String,
    pub vendor: String,
    pub architecture: String,
    pub source: JdkSource,
    pub os: Option<String>,
}

impl JdkInstallation {
    pub(crate) fn java_executable(&self) -> PathBuf {
        self.home
            .join("bin")
            .join(format!("java{}", env::consts::EXE_SUFFIX))
    }
}

#[derive(Clone, Debug, Default)]
pub struct JdkInventory {
    pub installations: Vec<JdkInstallation>,
    pub problems: Vec<String>,
    aliases: BTreeMap<PathBuf, PathBuf>,
}

impl JdkInventory {
    /// Resolves only the paths validated by this scan, without following links on the UI thread.
    pub fn installation(&self, path: &Path) -> Option<&JdkInstallation> {
        let path = SanitizedPath::new(path).as_path();
        let home = self.aliases.get(path).map_or(path, PathBuf::as_path);
        self.installations.iter().find(|jdk| jdk.home == home)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdkRole {
    Project,
    Module,
    Compiler,
    MavenImporter,
    MavenRunner,
    Gradle,
    MavenToolchain,
    Jdtls,
    Spring,
    Run,
}

impl JdkRole {
    pub fn key(self) -> &'static str {
        match self {
            Self::Project => "sdk",
            Self::Module => "module",
            Self::Compiler => "compiler",
            Self::MavenImporter => "maven_importer",
            Self::MavenRunner => "maven_runner",
            Self::Gradle => "gradle",
            Self::MavenToolchain => "maven_toolchain",
            Self::Jdtls => "jdtls",
            Self::Spring => "spring",
            Self::Run => "run",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JdkOrigin {
    UserDefault,
    Project,
    ProjectCompiler,
    Module(PathBuf),
    ModuleCompiler(PathBuf),
    Tool(JdkRole),
    Task,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JdkSelection {
    pub home: Option<PathBuf>,
    pub origin: Option<JdkOrigin>,
    pub language_level: Option<u32>,
    pub inherited: bool,
}

pub fn jdk_settings(cx: &App) -> JdkSettingsContent {
    cx.try_global::<SettingsStore>()
        .and_then(|store| store.get_content_for_file(SettingsFile::User))
        .and_then(|settings| settings.jdk.clone())
        .unwrap_or_default()
}

pub(super) fn project_settings<'a>(
    settings: &'a JdkSettingsContent,
    root: &Path,
) -> Option<&'a JdkProjectSettings> {
    settings.projects.as_ref()?.get(root.to_str()?)
}

pub fn resolve_jdk(
    settings: &JdkSettingsContent,
    root: &Path,
    module: Option<&Path>,
    role: JdkRole,
    run: Option<&str>,
) -> JdkSelection {
    let project = project_settings(settings, root);
    let project_sdk = project.and_then(|project| project.sdk.as_ref());
    let project_origin = if project_sdk.is_some() {
        JdkOrigin::Project
    } else {
        JdkOrigin::UserDefault
    };
    let mut sdk = project_sdk.or(settings.default.as_ref());
    let mut sdk_origin = project_origin.clone();
    let mut compiler = project.and_then(|project| project.compiler.as_ref());
    let mut compiler_origin = JdkOrigin::ProjectCompiler;
    let mut level = project.and_then(|project| project.language_level);
    let mut module_sdk = false;
    let mut module_compiler = false;
    if let (Some(modules), Some(relative)) = (
        project.and_then(|project| project.modules.as_ref()),
        module.and_then(|dir| dir.strip_prefix(root).ok()),
    ) {
        let mut key = String::new();
        for part in relative.components() {
            let std::path::Component::Normal(name) = part else {
                return JdkSelection::default();
            };
            let Some(name) = name.to_str() else {
                return JdkSelection::default();
            };
            if !key.is_empty() {
                key.push('/');
            }
            key.push_str(name);
            module_sdk = false;
            module_compiler = false;
            if let Some(binding) = modules.get(&key) {
                if let Some(home) = &binding.sdk {
                    sdk = Some(home);
                    sdk_origin = JdkOrigin::Module(root.join(&key));
                    module_sdk = true;
                }
                if let Some(home) = &binding.compiler {
                    compiler = Some(home);
                    compiler_origin = JdkOrigin::ModuleCompiler(root.join(&key));
                    module_compiler = true;
                }
                level = binding.language_level.or(level);
            }
        }
    }
    let tool = |home| (home, JdkOrigin::Tool(role), false);
    let (home, origin, inherited) = match role {
        JdkRole::Project => (
            project_sdk.or(settings.default.as_ref()),
            project_origin,
            project_sdk.is_none(),
        ),
        JdkRole::Module => (sdk, sdk_origin, !module_sdk),
        JdkRole::Compiler => (
            compiler.or(sdk),
            if compiler.is_some() {
                compiler_origin
            } else {
                sdk_origin
            },
            compiler.is_none() || (module.is_some() && !module_compiler),
        ),
        JdkRole::Run => {
            let named = project
                .and_then(|p| p.runs.as_ref())
                .and_then(|runs| run.and_then(|name| runs.get(name)));
            if named.is_some() {
                (named, JdkOrigin::Task, false)
            } else {
                (sdk, sdk_origin, true)
            }
        }
        JdkRole::MavenImporter => tool(project.and_then(|p| p.maven_importer.as_ref())),
        JdkRole::MavenRunner => tool(project.and_then(|p| p.maven_runner.as_ref())),
        JdkRole::Gradle => tool(project.and_then(|p| p.gradle.as_ref())),
        JdkRole::MavenToolchain => tool(project.and_then(|p| p.maven_toolchain.as_ref())),
        JdkRole::Jdtls => tool(project.and_then(|p| p.jdtls.as_ref())),
        JdkRole::Spring => tool(project.and_then(|p| p.spring.as_ref())),
    };
    JdkSelection {
        home: home.map(PathBuf::from),
        origin: home.map(|_| origin),
        language_level: level,
        inherited,
    }
}

fn architecture(value: &str) -> &str {
    match value {
        "arm64" | "aarch64" => "aarch64",
        "x64" | "x86_64" | "amd64" => "x86_64",
        "i386" | "i686" | "x86" => "x86",
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JdkCompatibilityIssue {
    Architecture,
    Platform,
    Jdtls,
    Spring,
    LanguageLevel,
}

pub fn compatibility_issue(
    jdk: &JdkInstallation,
    role: JdkRole,
    level: Option<u32>,
) -> Option<JdkCompatibilityIssue> {
    if jdk.architecture != "unknown"
        && architecture(&jdk.architecture) != architecture(env::consts::ARCH)
    {
        return Some(JdkCompatibilityIssue::Architecture);
    }
    if let Some(os) = &jdk.os {
        let os = os.to_ascii_lowercase();
        let platform = match os.as_str() {
            "darwin" | "mac os x" | "macosx" => "macos",
            name if name.starts_with("windows") => "windows",
            name => name,
        };
        if platform != env::consts::OS {
            return Some(JdkCompatibilityIssue::Platform);
        }
    }
    match role {
        JdkRole::Jdtls => (jdk.major != 25).then_some(JdkCompatibilityIssue::Jdtls),
        JdkRole::Spring => (jdk.major < 21).then_some(JdkCompatibilityIssue::Spring),
        JdkRole::MavenImporter | JdkRole::MavenRunner | JdkRole::Gradle => None,
        _ => level
            .filter(|level| !(8..=jdk.major).contains(level))
            .map(|_| JdkCompatibilityIssue::LanguageLevel),
    }
}

pub fn check_compatibility(jdk: &JdkInstallation, role: JdkRole, level: Option<u32>) -> Result<()> {
    use JdkCompatibilityIssue::*;
    let Some(issue) = compatibility_issue(jdk, role, level) else {
        return Ok(());
    };
    Err(match issue {
        Architecture => anyhow::anyhow!(
            "JDK architecture {} does not match {}",
            jdk.architecture,
            env::consts::ARCH
        ),
        Platform => anyhow::anyhow!(
            "JDK platform {} does not match {}",
            jdk.os.as_deref().unwrap_or("unknown"),
            env::consts::OS
        ),
        Jdtls => anyhow::anyhow!("JDT LS requires JDK 25, selected JDK {}", jdk.major),
        Spring => anyhow::anyhow!(
            "Spring Tools requires JDK 21 or newer, selected JDK {}",
            jdk.major
        ),
        LanguageLevel => anyhow::anyhow!(
            "Java language level {} is incompatible with JDK {}",
            level.unwrap_or_default(),
            jdk.major
        ),
    })
}

pub fn inspect_jdk(home: &Path, excluded_roots: &[PathBuf]) -> Result<JdkInstallation> {
    inspect_installation(home, excluded_roots).map(|(jdk, _)| jdk)
}

fn inspect_installation(
    home: &Path,
    excluded_roots: &[PathBuf],
) -> Result<(JdkInstallation, PathBuf)> {
    ensure!(home.is_absolute(), "JDK home must be an absolute path");
    let directory = home
        .canonicalize()
        .context("JDK home is missing or inaccessible")?;
    let requested = SanitizedPath::new(home).as_path();
    for root in excluded_roots {
        let resolved = root.canonicalize().unwrap_or_else(|_| root.clone());
        // A project can replace a symlink even when its current target is outside the worktree.
        ensure!(
            !requested.starts_with(SanitizedPath::new(root).as_path())
                && !requested.starts_with(SanitizedPath::new(&resolved).as_path())
                && !directory.starts_with(&resolved),
            "A JDK inside a project cannot be used"
        );
    }
    let bundle_home = directory.join("Contents/Home");
    let installation = if bundle_home.join("release").is_file() {
        &bundle_home
    } else {
        &directory
    };
    // A macOS shim can link release and bin into a nested .jdk bundle.
    let release = installation
        .join("release")
        .canonicalize()
        .context("Missing JDK release file")?;
    ensure!(
        release.starts_with(installation) && release.ends_with("release"),
        "JDK release file points outside its installation"
    );
    let home = release.parent().context("Invalid JDK home")?;
    for root in excluded_roots {
        ensure!(
            !home.starts_with(root.canonicalize().unwrap_or_else(|_| root.clone())),
            "Project-local JDKs cannot be used"
        );
    }
    let metadata = release.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() < 65536,
        "Invalid JDK release file"
    );
    let mut text = String::new();
    fs::File::open(&release)?
        .take(65536)
        .read_to_string(&mut text)?;
    ensure!(text.len() < 65536, "Oversized JDK release file");
    let field = |key: &str| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.trim().trim_matches('"'))
            .filter(|value| {
                !value.is_empty() && value.len() < 256 && !value.chars().any(char::is_control)
            })
    };
    let version = field("JAVA_VERSION").context("Missing JAVA_VERSION in JDK release")?;
    let major = major(version)
        .filter(|value| (8..=99).contains(value))
        .context("Unsupported Java version")?;
    let platform = if major == 8 {
        "jre/lib/rt.jar"
    } else {
        "lib/modules"
    };
    for name in ["bin/java", "bin/javac", platform] {
        let suffix = if name == platform {
            ""
        } else {
            env::consts::EXE_SUFFIX
        };
        let file = home.join(format!("{name}{suffix}"));
        let target = file
            .canonicalize()
            .with_context(|| format!("Missing JDK component {name}"))?;
        ensure!(
            target.starts_with(home),
            "JDK component {name} escapes the installation"
        );
        let info = target.metadata()?;
        ensure!(
            info.is_file() && info.len() > 0,
            "Incomplete JDK component {name}"
        );
        #[cfg(unix)]
        if name != platform {
            use std::os::unix::fs::PermissionsExt as _;
            ensure!(
                info.permissions().mode() & 0o111 != 0,
                "JDK component {name} is not executable"
            );
        }
    }
    let jdk = JdkInstallation {
        home: SanitizedPath::new(home).as_path().to_owned(),
        major,
        version: version.to_owned(),
        vendor: field("IMPLEMENTOR")
            .or_else(|| field("JAVA_VENDOR"))
            .unwrap_or("unknown")
            .to_owned(),
        architecture: architecture(field("OS_ARCH").unwrap_or("unknown")).to_owned(),
        os: field("OS_NAME").map(str::to_owned),
        source: JdkSource::Manual,
    };
    Ok((jdk, directory))
}

pub(super) fn candidates() -> Vec<(PathBuf, JdkSource)> {
    let mut result = Vec::new();
    if let Ok(executable) = env::current_exe()
        && let Some(directory) = executable.parent()
    {
        let resources = if cfg!(target_os = "macos") && directory.ends_with("Contents/MacOS") {
            directory.join("../Resources")
        } else {
            directory.to_owned()
        };
        result.push((resources.join("jdtls-jdk"), JdkSource::Bundled));
    }
    for name in ["JAVA_HOME", "JDK_HOME"] {
        if let Some(home) = env::var_os(name) {
            result.push((home.into(), JdkSource::Environment));
        }
    }
    for version in 8..=30 {
        for name in [
            format!("JAVA_{version}_HOME"),
            format!("JAVA{version}_HOME"),
            format!("JDK{version}_HOME"),
        ] {
            if let Some(home) = env::var_os(name) {
                result.push((home.into(), JdkSource::Environment));
            }
        }
    }
    let home = paths::home_dir();
    let mut directories = vec![
        home.join(".jdks"),
        home.join(".sdkman/candidates/java"),
        home.join(".asdf/installs/java"),
        home.join(".local/share/mise/installs/java"),
    ];
    if cfg!(target_os = "macos") {
        directories.extend([
            home.join("Library/Java/JavaVirtualMachines"),
            PathBuf::from("/Library/Java/JavaVirtualMachines"),
        ]);
        for prefix in ["/opt/homebrew/opt", "/usr/local/opt"] {
            for name in [
                "openjdk",
                "openjdk@8",
                "openjdk@11",
                "openjdk@17",
                "openjdk@21",
                "openjdk@25",
            ] {
                result.push((
                    Path::new(prefix).join(name).join("libexec/openjdk.jdk"),
                    JdkSource::System,
                ));
            }
        }
    } else if cfg!(windows) {
        if let Some(program_files) = env::var_os("ProgramFiles") {
            for vendor in [
                "Java",
                "Eclipse Adoptium",
                "Microsoft",
                "Zulu",
                "Amazon Corretto",
                "BellSoft",
            ] {
                directories.push(Path::new(&program_files).join(vendor));
            }
        }
    } else {
        directories.extend([
            PathBuf::from("/usr/lib/jvm"),
            PathBuf::from("/usr/local/lib/jvm"),
        ]);
    }
    let managed = paths::data_dir().join("jdks");
    for dir in std::iter::once(&managed).chain(&directories) {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut homes: Vec<_> = entries
            .take(256)
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| entry.path())
            .collect();
        homes.sort();
        let source = if *dir == managed {
            JdkSource::Managed
        } else {
            JdkSource::System
        };
        result.extend(homes.into_iter().rev().map(|home| (home, source)));
    }
    result
}

pub(super) fn hidden_homes(
    config: &JdkSettingsContent,
    excluded_roots: &[PathBuf],
) -> BTreeSet<PathBuf> {
    config
        .hidden
        .iter()
        .flatten()
        .map(|path| {
            inspect_jdk(Path::new(path), excluded_roots)
                .map(|jdk| jdk.home)
                .unwrap_or_else(|_| PathBuf::from(path))
        })
        .collect()
}

fn configured_homes(config: &JdkSettingsContent) -> BTreeSet<String> {
    let mut configured = BTreeSet::new();
    configured.extend(config.default.iter().cloned());
    for project in config.projects.iter().flat_map(|items| items.values()) {
        for home in [
            &project.sdk,
            &project.compiler,
            &project.maven_importer,
            &project.maven_runner,
            &project.gradle,
            &project.maven_toolchain,
            &project.jdtls,
            &project.spring,
        ]
        .into_iter()
        .flatten()
        {
            configured.insert(home.clone());
        }
        for binding in project.modules.iter().flat_map(|items| items.values()) {
            configured.extend(binding.sdk.iter().chain(&binding.compiler).cloned());
        }
        configured.extend(
            project
                .runs
                .iter()
                .flat_map(|items| items.values())
                .cloned(),
        );
    }
    configured
}

pub(crate) fn same_jdk_inventory(left: &JdkSettingsContent, right: &JdkSettingsContent) -> bool {
    left == right
        || (left.homes == right.homes
            && left.hidden == right.hidden
            && configured_homes(left) == configured_homes(right))
}

pub fn scan_jdks(config: &JdkSettingsContent, excluded_roots: &[PathBuf]) -> JdkInventory {
    let mut inventory = JdkInventory::default();
    let hidden = hidden_homes(config, excluded_roots);
    let mut by_path = BTreeMap::new();
    let configured = configured_homes(config);
    let candidates = config
        .homes
        .iter()
        .flatten()
        .map(|home| (PathBuf::from(home), JdkSource::Manual))
        .chain(candidates())
        .chain(
            configured
                .into_iter()
                .map(|home| (PathBuf::from(home), JdkSource::Configured)),
        );
    for (path, source) in candidates {
        match inspect_installation(&path, excluded_roots) {
            Ok((mut jdk, directory)) => {
                if hidden.contains(&jdk.home) {
                    continue;
                }
                for alias in [&path, &directory] {
                    let alias = SanitizedPath::new(alias).as_path();
                    if alias != jdk.home {
                        inventory.aliases.insert(alias.to_owned(), jdk.home.clone());
                    }
                }
                jdk.source = source;
                by_path.entry(jdk.home.clone()).or_insert(jdk);
            }
            Err(error)
                if matches!(
                    source,
                    JdkSource::Configured | JdkSource::Manual | JdkSource::Managed
                ) =>
            {
                inventory
                    .problems
                    .push(format!("{} · {error}", path.display()));
            }
            Err(_) => {}
        }
    }
    // Some tools report the bundle, even when the configured path was Contents/Home.
    for home in by_path.keys() {
        if home.ends_with("Contents/Home")
            && let Some(bundle) = home.parent().and_then(Path::parent)
            && !inventory.aliases.contains_key(bundle)
            && inspect_jdk(bundle, excluded_roots).is_ok_and(|jdk| jdk.home == *home)
        {
            inventory.aliases.insert(bundle.to_owned(), home.clone());
        }
    }
    inventory.installations = by_path.into_values().collect();
    inventory.installations.sort_by(|left, right| {
        right
            .major
            .cmp(&left.major)
            .then_with(|| left.vendor.cmp(&right.vendor))
    });
    inventory.problems.sort();
    inventory.problems.dedup();
    inventory
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JavaTaskBinding {
    pub worktree: settings::WorktreeId,
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub excluded: Vec<PathBuf>,
    pub role: JdkRole,
    pub selection: JdkSelection,
}

impl JavaTaskBinding {
    pub fn validated(&self) -> Result<JdkInstallation> {
        let cwd = self
            .cwd
            .canonicalize()
            .context("Java task directory does not exist")?;
        let root = self
            .root
            .canonicalize()
            .context("Java worktree does not exist")?;
        ensure!(
            cwd.starts_with(&root)
                && self.cwd.strip_prefix(&self.root).ok() == cwd.strip_prefix(&root).ok(),
            "Java task directory escapes or aliases the selected module"
        );
        let home = self
            .selection
            .home
            .as_deref()
            .context("Select an SDK for this Java task")?;
        let jdk = inspect_jdk(home, &self.excluded)
            .with_context(|| format!("Invalid {} JDK {}", self.role.key(), home.display()))?;
        check_compatibility(&jdk, self.role, self.selection.language_level)?;
        Ok(jdk)
    }

    pub fn apply(
        &self,
        jdk: &JdkInstallation,
        task: &mut task::SpawnInTerminal,
        env: &mut collections::HashMap<String, String>,
    ) -> Result<()> {
        let compiler = self.role == JdkRole::Compiler;
        let command = if compiler { "javac" } else { "java" };
        let executable = jdk
            .home
            .join("bin")
            .join(format!("{command}{}", std::env::consts::EXE_SUFFIX));
        task.command = Some(
            executable
                .to_str()
                .context("Invalid Java executable path")?
                .to_owned(),
        );
        if compiler && let Some(level) = self.selection.language_level {
            let mut explicit = false;
            for (index, arg) in task.args.iter().enumerate() {
                let (option, value) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
                if matches!(
                    option,
                    "--release" | "-source" | "--source" | "-target" | "--target"
                ) {
                    let value = value.or_else(|| task.args.get(index + 1).map(String::as_str));
                    ensure!(
                        value.and_then(major) == Some(level),
                        "Task compiler arguments conflict with Java language level {level}"
                    );
                    explicit = true;
                }
            }
            if !explicit {
                let args = if jdk.major == 8 {
                    vec![
                        "-source".into(),
                        "1.8".into(),
                        "-target".into(),
                        "1.8".into(),
                    ]
                } else {
                    vec!["--release".into(), level.to_string()]
                };
                task.args.splice(..0, args);
            }
        }
        let inherited = env
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, path)| path.clone())
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        task.env.retain(|key, _| {
            !key.eq_ignore_ascii_case("JAVA_HOME") && !key.eq_ignore_ascii_case("PATH")
        });
        env.retain(|key, _| {
            !key.eq_ignore_ascii_case("JAVA_HOME") && !key.eq_ignore_ascii_case("PATH")
        });
        let path =
            std::env::join_paths(std::iter::once(jdk.home.join("bin")).chain(
                std::env::split_paths(&inherited).filter(|part| !part.as_os_str().is_empty()),
            ))?;
        env.insert(
            "PATH".into(),
            path.into_string()
                .map_err(|_| anyhow::anyhow!("Invalid JDK path"))?,
        );
        env.insert(
            "JAVA_HOME".into(),
            jdk.home.to_str().context("Invalid JDK home")?.to_owned(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{JavaHomes, tests::jdk};
    use super::*;
    use settings::WorktreeId;
    use task::SpawnInTerminal;

    #[test]
    fn hiding_a_bundle_also_hides_its_verified_home() -> Result<()> {
        let base = tempfile::tempdir()?;
        let bundle = base.path().join("sample.jdk");
        let home = jdk(&bundle.join("Contents/Home"), "17")?;
        let mut config = JdkSettingsContent::default();
        config.register(&home)?;
        config.remove(&bundle)?;
        let inventory = scan_jdks(&config, &[]);
        assert!(!inventory.installations.iter().any(|jdk| jdk.home == home));
        assert!(inventory.installation(&bundle).is_none());
        assert!(inventory.installation(&home).is_none());
        Ok(())
    }

    #[test]
    fn lookup_preserves_validated_bundle_aliases_without_rereading_the_disk() -> Result<()> {
        let base = tempfile::tempdir()?;
        let bundle = SanitizedPath::new(&base.path().canonicalize()?).join("sample.jdk");
        let home = jdk(&bundle.join("Contents/Home"), "17")?;
        let other = jdk(&base.path().join("other"), "17")?;
        let root = base.path().join("project");
        let forbidden = jdk(&root.join("sdk"), "17")?;
        let mut config = JdkSettingsContent::default();
        config.register(&home)?;
        config.register(&other)?;
        config.assign(&root, None, "sdk", None, Some(&forbidden))?;
        let inventory = scan_jdks(&config, std::slice::from_ref(&root));
        fs::remove_file(home.join("release"))?;
        let sdk = inventory.installation(&bundle).context("bundle")?;
        assert_eq!(sdk.home, home);
        assert_eq!(inventory.installation(&home), Some(sdk));
        assert_eq!(
            inventory.installation(&other).context("second JDK")?.home,
            other
        );
        assert!(inventory.installation(&forbidden).is_none());
        assert!(inventory.installation(&bundle.join("Contents")).is_none());
        assert!(scan_jdks(&config, &[root]).installation(&home).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lookup_only_merges_verified_release_and_symlink_aliases() -> Result<()> {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir()?;
        let shim = base.path().canonicalize()?.join("shim");
        let bundle = shim.join("sample.jdk");
        let home = jdk(&bundle.join("Contents/Home"), "17")?;
        symlink(home.join("release"), shim.join("release"))?;
        let link = base.path().join("current");
        symlink(&shim, &link)?;
        let broken = base.path().join("broken");
        fs::create_dir(&broken)?;
        symlink(home.join("release"), broken.join("release"))?;
        let mut config = JdkSettingsContent::default();
        config.register(&link)?;
        config.register(&broken)?;
        config.set_default(Some(&bundle))?;
        let inventory = scan_jdks(&config, &[]);
        let selected = inventory.installation(&home).context("real home")?;
        for alias in [&shim, &link, &bundle] {
            assert_eq!(inventory.installation(alias), Some(selected));
        }
        assert!(inventory.installation(&broken).is_none());
        assert_eq!(
            inventory
                .installations
                .iter()
                .filter(|item| item.home == home)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn incompatible_project_and_inherited_module_levels_do_not_bind_jdt() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let sdk = jdk(&base.path().join("project-sdk"), "17")?;
        let module = jdk(&base.path().join("module-sdk"), "21")?;
        let mut config = JdkSettingsContent::default();
        config.assign(&root, None, "sdk", None, Some(&sdk))?;
        config.set_level(&root, None, Some(21))?;
        config.set_level(&root, Some(&root.join("parent")), Some(25))?;
        config.assign(
            &root,
            Some(&root.join("parent/child")),
            "module",
            None,
            Some(&module),
        )?;
        let installations = JavaHomes {
            config,
            ..Default::default()
        }
        .discover(&root);
        assert_eq!(installations.project_sdk, None);
        assert!(installations.module_sdks.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn worktree_alias_cannot_select_an_external_jdk() -> Result<()> {
        let base = tempfile::tempdir()?;
        let home = jdk(&base.path().join("jdk"), "25")?;
        let root = base.path().join("project");
        fs::create_dir(&root)?;
        let alias = root.join("replacement");
        std::os::unix::fs::symlink(home, &alias)?;
        assert!(inspect_jdk(&alias, &[root]).is_err());
        Ok(())
    }

    #[test]
    fn preserves_distinct_installations_and_rejects_other_worktrees() -> Result<()> {
        let base = tempfile::tempdir()?;
        let first = jdk(&base.path().join("first"), "17.0.9")?;
        let other = jdk(&base.path().join("other"), "17.0.15")?;
        let second_project = base.path().join("second");
        let forbidden = jdk(&second_project.join("fake"), "21.0.1")?;
        fs::write(
            other.join("release"),
            format!(
                "JAVA_VERSION=\"17.0.15\"\nIMPLEMENTOR=\"Sample vendor\"\nOS_ARCH=\"{}\"\n",
                env::consts::ARCH
            ),
        )?;
        let mut config = JdkSettingsContent::default();
        for home in [&first, &other, &forbidden] {
            config.register(home)?;
        }
        let inventory = scan_jdks(&config, &[second_project]);
        assert!(
            inventory
                .installations
                .iter()
                .any(|item| item.home == first)
        );
        let second = inventory
            .installations
            .iter()
            .find(|item| item.home == other)
            .context("second JDK 17")?;
        assert_eq!(second.vendor, "Sample vendor");
        assert_eq!(second.source, JdkSource::Manual);
        assert!(
            !inventory
                .installations
                .iter()
                .any(|item| item.home == forbidden)
        );
        assert!(inventory.problems.iter().any(|item| item.contains("fake")));
        config.remove(&first)?;
        assert!(
            !scan_jdks(&config, &[])
                .installations
                .iter()
                .any(|item| item.home == first)
        );
        assert!(first.join("release").is_file());
        Ok(())
    }

    #[test]
    fn deepest_module_and_named_runtime_do_not_leak_between_projects() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("first");
        let second = base.path().join("second");
        let parent = root.join("backend");
        let module = parent.join("web");
        let nested = module.join("src/test");
        let old = base.path().join("8");
        let main = base.path().join("17");
        let run = base.path().join("21");
        let compiler = base.path().join("25");
        let mut settings = JdkSettingsContent::default();
        settings.set_default(Some(&old))?;
        settings.assign(&root, None, "sdk", None, Some(&main))?;
        settings.assign(&root, Some(&parent), "module", None, Some(&old))?;
        settings.assign(&root, Some(&module), "module", None, Some(&run))?;
        settings.assign(&root, Some(&module), "compiler", None, Some(&compiler))?;
        settings.assign(&root, None, "run", Some("debug web"), Some(&main))?;
        settings.set_level(&root, None, Some(8))?;
        settings.set_level(&root, Some(&module), Some(17))?;
        let selected =
            |root: &Path, role, task| resolve_jdk(&settings, root, Some(&nested), role, task);
        assert!(selected(&root, JdkRole::Module, None).inherited);
        assert!(selected(&root, JdkRole::Compiler, None).inherited);
        assert_eq!(
            selected(&root, JdkRole::Module, None).origin,
            Some(JdkOrigin::Module(module.clone()))
        );
        assert_eq!(
            selected(&root, JdkRole::Compiler, None).origin,
            Some(JdkOrigin::ModuleCompiler(module.clone()))
        );
        assert_eq!(
            selected(&root, JdkRole::Run, Some("debug web")).origin,
            Some(JdkOrigin::Task)
        );
        assert_eq!(
            selected(&root, JdkRole::Run, Some("other")).origin,
            Some(JdkOrigin::Module(module.clone()))
        );
        assert_eq!(
            selected(&second, JdkRole::Module, None).origin,
            Some(JdkOrigin::UserDefault)
        );
        assert_eq!(
            selected(&root, JdkRole::Project, None).origin,
            Some(JdkOrigin::Project)
        );
        assert!(!resolve_jdk(&settings, &root, Some(&module), JdkRole::Module, None).inherited);
        assert_eq!(
            selected(&root, JdkRole::Module, None).home.as_ref(),
            Some(&run)
        );
        assert_eq!(
            selected(&root, JdkRole::Compiler, None).home.as_ref(),
            Some(&compiler)
        );
        assert_eq!(
            selected(&root, JdkRole::Compiler, None).language_level,
            Some(17)
        );
        assert_eq!(
            selected(&root, JdkRole::Run, Some("debug web"))
                .home
                .as_ref(),
            Some(&main)
        );
        assert_eq!(
            selected(&root, JdkRole::Run, Some("other")).home.as_ref(),
            Some(&run)
        );
        assert_eq!(
            selected(&second, JdkRole::Run, Some("debug web"))
                .home
                .as_ref(),
            Some(&old)
        );
        for role in [
            JdkRole::MavenImporter,
            JdkRole::MavenRunner,
            JdkRole::Gradle,
            JdkRole::MavenToolchain,
            JdkRole::Jdtls,
            JdkRole::Spring,
        ] {
            assert_eq!(selected(&root, role, None).home, None);
            assert_eq!(selected(&root, role, None).origin, None);
        }
        settings.assign(&root, None, "gradle", None, Some(&run))?;
        assert_eq!(
            resolve_jdk(&settings, &root, None, JdkRole::Gradle, None).origin,
            Some(JdkOrigin::Tool(JdkRole::Gradle))
        );
        let resolve = |project: &Path, role| resolve_jdk(&settings, project, None, role, None).home;
        assert_eq!(resolve(&root, JdkRole::Gradle).as_ref(), Some(&run));
        assert_eq!(resolve(&root, JdkRole::Project).as_ref(), Some(&main));
        assert_eq!(resolve(&second, JdkRole::Gradle), None);
        assert_eq!(resolve(&root, JdkRole::MavenRunner), None);
        Ok(())
    }

    #[test]
    fn compiler_inheritance_tracks_the_binding_even_when_paths_are_identical() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let parent = root.join("parent");
        let child = parent.join("child");
        let sdk = base.path().join("same");
        let mut settings = JdkSettingsContent::default();
        let selection = |settings: &JdkSettingsContent| {
            resolve_jdk(settings, &root, Some(&child), JdkRole::Compiler, None)
        };
        assert_eq!(selection(&settings).origin, None);
        settings.assign(&root, Some(&child), "module", None, Some(&sdk))?;
        assert_eq!(
            selection(&settings).origin,
            Some(JdkOrigin::Module(child.clone()))
        );
        settings.assign(&root, None, "compiler", None, Some(&sdk))?;
        assert_eq!(
            selection(&settings).origin,
            Some(JdkOrigin::ProjectCompiler)
        );
        settings.assign(&root, Some(&parent), "compiler", None, Some(&sdk))?;
        assert_eq!(
            selection(&settings).origin,
            Some(JdkOrigin::ModuleCompiler(parent))
        );
        assert!(selection(&settings).inherited);
        settings.assign(&root, Some(&child), "compiler", None, Some(&sdk))?;
        assert_eq!(
            selection(&settings).origin,
            Some(JdkOrigin::ModuleCompiler(child.clone()))
        );
        assert!(!selection(&settings).inherited);
        Ok(())
    }

    #[test]
    fn wrong_version_inaccessible_and_damaged_homes_never_replace_a_binding() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let home = jdk(&directory.path().join("jdk"), "17.0.14")?;
        let mut item = inspect_jdk(&home, &[])?;
        for role in [JdkRole::Spring, JdkRole::Jdtls, JdkRole::Compiler] {
            assert!(check_compatibility(&item, role, Some(21)).is_err());
        }
        item.architecture = "wrong-arch".into();
        assert!(check_compatibility(&item, JdkRole::Run, None).is_err());
        let mut config = JdkSettingsContent::default();
        let root = directory.path().join("project");
        let working = jdk(&directory.path().join("good"), "25.0.5")?;
        config.assign(&root, None, "jdtls", None, Some(&home))?;
        let homes = JavaHomes {
            launcher: Some(working),
            config,
            ..Default::default()
        };
        assert!(homes.discover(&root).launcher().is_err());
        assert!(inspect_jdk(&directory.path().join("missing"), &[]).is_err());
        fs::remove_file(home.join("lib/modules"))?;
        assert!(inspect_jdk(&home, &[]).is_err());
        Ok(())
    }

    #[test]
    fn explicit_sdk_maps_to_jdt_without_changing_the_server_vm() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("project");
        let sdk = jdk(&directory.path().join("sdk"), "17.0.14")?;
        let launch = jdk(&directory.path().join("runtime"), "25.0.5")?;
        let module = jdk(&directory.path().join("legacy"), "1.8.0_514")?;
        let mut config = JdkSettingsContent::default();
        config.assign(&root, None, "jdtls", None, Some(&launch))?;
        config.assign(&root, None, "sdk", None, Some(&sdk))?;
        config.assign(
            &root,
            Some(&root.join("old")),
            "module",
            None,
            Some(&module),
        )?;
        let installations = JavaHomes {
            config: config.clone(),
            ..Default::default()
        }
        .discover(&root);
        let mut settings = serde_json::json!({"java":{"configuration":{"runtimes":[{"name":"JavaSE-17","path":"old"},{"name":"JavaSE-21","default":true}]}}});
        installations.merge_runtimes(&mut settings);
        let runtimes = settings
            .pointer("/java/configuration/runtimes")
            .and_then(|value| value.as_array())
            .context("runtimes")?;
        assert_eq!(
            runtimes
                .iter()
                .filter(|item| item["default"] == true)
                .count(),
            1
        );
        assert!(runtimes.iter().any(|item| item["name"] == "JavaSE-17"
            && item["path"] == serde_json::json!(sdk)
            && item["default"] == true));
        assert!(
            runtimes
                .iter()
                .any(|item| item["name"] == "JavaSE-1.8"
                    && item["path"] == serde_json::json!(module))
        );
        assert_eq!(installations.launcher()?, launch);
        let mut initial = serde_json::json!({"java":{"configuration":{"runtimes":[
            {"name":"JavaSE-17","path":"old"},
            {"name":"JavaSE-21","path":"legacy","default":true}
        ]}}});
        super::super::initialize_runtimes(
            &config,
            &root,
            &mut initial,
            settings
                .pointer("/java/configuration/runtimes")
                .context("workspace settings")?,
            &[],
        );
        let mappings = initial
            .pointer("/java/configuration/runtimes")
            .and_then(|items| items.as_array())
            .context("initial mappings")?;
        assert_eq!(
            mappings
                .iter()
                .filter(|item| item["default"] == true)
                .count(),
            1
        );
        assert!(
            mappings
                .iter()
                .any(|item| item["path"] == serde_json::json!(sdk) && item["default"] == true)
        );
        assert!(
            mappings
                .iter()
                .any(|item| item["path"] == "legacy" && item["default"] != true)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacement_links_are_rejected_at_launch() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let home = jdk(&base.path().join("sdk"), "17")?;
        let attacker = jdk(&root.join("sdk"), "17")?;
        let target = home.join("bin/javac");
        fs::remove_file(&target)?;
        std::os::unix::fs::symlink(attacker.join("bin/javac"), target)?;
        assert!(inspect_jdk(&home, &[root]).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated JDK 17, 21, 25 and an existing Java fixture"]
    fn real_multi_jdk_tasks_and_services() -> Result<()> {
        use smol::process::Command;
        let home = |version| {
            env::var_os(format!("LUMA_JDK_{version}"))
                .map(PathBuf::from)
                .context("JDK home")
        };
        let root = tempfile::tempdir()?;
        let cwd = root.path().canonicalize()?;
        let before = env::var_os("JAVA_HOME");
        let mut settings = JdkSettingsContent::default();
        for (role, version) in [
            ("sdk", 21),
            ("compiler", 17),
            ("run", 21),
            ("jdtls", 25),
            ("spring", 21),
        ] {
            settings.assign(&cwd, None, role, Some("App"), Some(&home(version)?))?;
        }
        settings.set_level(&cwd, None, Some(8))?;
        for role in [JdkRole::Compiler, JdkRole::Run] {
            let binding = JavaTaskBinding {
                root: cwd.clone(),
                cwd: cwd.clone(),
                worktree: WorktreeId::from_usize(1),
                excluded: vec![cwd.clone()],
                role,
                selection: resolve_jdk(&settings, &cwd, None, role, Some("App")),
            };
            let jdk = binding.validated()?;
            let mut task = SpawnInTerminal::default();
            let mut env = collections::HashMap::default();
            binding.apply(&jdk, &mut task, &mut env)?;
            let mut command = Command::new(task.command.context("task executable")?);
            command.current_dir(&cwd).envs(env).args(&task.args);
            if role == JdkRole::Compiler {
                let source = env::var_os("LUMA_JDK_SAMPLE").context("Java fixture")?;
                let output = smol::block_on(
                    command
                        .arg("-proc:none")
                        .arg("-d")
                        .arg(&cwd)
                        .arg(source)
                        .output(),
                )?;
                ensure!(output.status.success(), "javac compilation failed");
                let class = fs::read(cwd.join("org/apache/commons/collections4/Factory.class"))?;
                assert_eq!(class.get(6..8), Some([0u8, 52].as_slice()));
                println!("javac {} compiled a Java 8 class (major 52)", jdk.version);
            } else {
                let output = smol::block_on(command.arg("-version").output())?;
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stderr).contains(&jdk.version)
                );
                println!("java task used {}", jdk.version);
            }
        }
        for (spring, version) in [(true, 21), (false, 25)] {
            let homes = JavaHomes {
                config: settings.clone(),
                spring,
                ..Default::default()
            };
            let mut binary = lsp::LanguageServerBinary {
                path: "java".into(),
                env: None,
                arguments: vec![],
            };
            homes.discover(&cwd).configure_binary(&mut binary)?;
            let output = smol::block_on(
                Command::new(binary.path)
                    .envs(binary.env.unwrap_or_default())
                    .arg("-version")
                    .output(),
            )?;
            ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stderr).contains(&format!("\"{version}.")),
                "Service JVM mismatch"
            );
            println!(
                "{} launcher used JDK {version}",
                if spring { "Spring Tools" } else { "JDT LS" }
            );
        }
        assert_eq!(env::var_os("JAVA_HOME"), before);
        Ok(())
    }
}
