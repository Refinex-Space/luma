pub(crate) use catalog::{JavaTaskBinding, same_jdk_inventory};
mod catalog;
pub mod installer;
pub use catalog::{
    JdkCompatibilityIssue, JdkInstallation, JdkInventory, JdkOrigin, JdkRole, JdkSelection,
    JdkSource, check_compatibility, compatibility_issue, inspect_jdk, jdk_settings, resolve_jdk,
    scan_jdks,
};

use crate::project_settings::ProjectSettings;
use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::App;
use lsp::LanguageServerName;
use serde_json::{Value, json};
use settings::{JdkSettingsContent, Settings as _};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
};
use util::paths::SanitizedPath;

pub(crate) const JDTLS: LanguageServerName = LanguageServerName::new_static("jdtls");

pub fn java_service_role(server: &LanguageServerName) -> Option<JdkRole> {
    if *server == JDTLS {
        return Some(JdkRole::Jdtls);
    }
    match server.0.as_str() {
        "spring-boot"
        | "spring-boot-ls"
        | "spring-boot-language-server"
        | "spring-tools"
        | "springboot" => Some(JdkRole::Spring),
        _ => None,
    }
}

pub(crate) fn local_roots(
    store: &gpui::Entity<crate::worktree_store::WorktreeStore>,
    cx: &App,
) -> Vec<PathBuf> {
    store
        .read(cx)
        .visible_worktrees(cx)
        .filter_map(|tree| {
            let tree = tree.read(cx);
            (tree.is_local() && !tree.is_single_file()).then(|| tree.abs_path().to_path_buf())
        })
        .collect()
}

#[derive(Default)]
pub struct JavaHomes {
    launcher: Option<PathBuf>,
    runtimes: Vec<(u32, PathBuf)>,
    config: JdkSettingsContent,
    excluded_roots: Vec<PathBuf>,
    spring: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JdkPreview {
    pub jdt_launcher: Option<PathBuf>,
    pub project_sdk: Option<PathBuf>,
    pub runtimes: BTreeMap<u32, PathBuf>,
}

#[derive(Default)]
pub(crate) struct Installations {
    homes: BTreeMap<u32, PathBuf>,
    launcher_override: Option<Result<PathBuf, String>>,
    project_sdk: Option<(u32, PathBuf)>,
    module_sdks: BTreeMap<u32, PathBuf>,
    excluded_agent_roots: Vec<PathBuf>,
}

fn major(version: &str) -> Option<u32> {
    version
        .strip_prefix("1.")
        .unwrap_or(version)
        .split(['.', '-', '+'])
        .next()?
        .parse()
        .ok()
}

fn runtime_name(version: u32) -> String {
    if version == 8 {
        "JavaSE-1.8".to_owned()
    } else {
        format!("JavaSE-{version}")
    }
}

fn configured_home(value: &Value) -> Option<PathBuf> {
    let path = Path::new(value.as_str()?);
    Some(match path.strip_prefix("~") {
        Ok(relative) => paths::home_dir().join(relative),
        Err(_) => path.to_path_buf(),
    })
}

pub(crate) fn jdt_launcher_hint() -> &'static str {
    i18n::t(
        "JDT LS requires a full JDK 25. Select one in Project Structure → Build tools → JDT LS.",
    )
}

impl JavaHomes {
    pub fn for_user(cx: &App) -> Self {
        Self::from_config(cx, jdk_settings(cx), Vec::new())
    }

    pub fn for_settings(
        cx: &App,
        settings: &JdkSettingsContent,
        excluded_roots: Vec<PathBuf>,
    ) -> Self {
        Self::from_config(cx, settings.clone(), excluded_roots)
    }

    fn from_config(cx: &App, config: JdkSettingsContent, excluded_roots: Vec<PathBuf>) -> Self {
        let mut homes = Self {
            config,
            excluded_roots,
            ..Default::default()
        };
        let Some(settings) = ProjectSettings::get_global(cx).lsp.get(&JDTLS) else {
            return homes;
        };
        if let Some(options) = settings.initialization_options.as_ref() {
            homes.add_runtimes(options.pointer("/settings/java/configuration/runtimes"));
        }
        if let Some(config) = settings.settings.as_ref() {
            homes.launcher = config
                .get("java_home")
                .or_else(|| config.pointer("/java/home"))
                .and_then(configured_home);
            homes.add_runtimes(config.pointer("/java/configuration/runtimes"));
            homes.add_runtimes(
                config.pointer("/initialization_options/settings/java/configuration/runtimes"),
            );
        }
        homes
    }

    /// Run on a background executor. This probes the same installations as a new JDT LS launch.
    pub fn project_preview(self, root: &Path) -> JdkPreview {
        let installations = self.discover(root);
        JdkPreview {
            jdt_launcher: installations.launcher().ok().map(Path::to_owned),
            runtimes: installations.runtime_mappings(),
            project_sdk: installations.project_sdk.map(|(_, home)| home),
        }
    }

    fn add_runtimes(&mut self, values: Option<&Value>) {
        if let Some(runtimes) = values.and_then(Value::as_array) {
            self.runtimes.extend(runtimes.iter().filter_map(|runtime| {
                let version = major(runtime.get("name")?.as_str()?.strip_prefix("JavaSE-")?)?;
                Some((version, configured_home(runtime.get("path")?)?))
            }));
        }
    }

    pub(crate) fn for_server(
        server: &LanguageServerName,
        root: &Path,
        excluded_roots: impl FnOnce() -> Vec<PathBuf>,
        cx: &App,
    ) -> Option<Self> {
        let spring = java_service_role(server)? == JdkRole::Spring;
        let mut homes = Self::for_user(cx);
        if spring
            && resolve_jdk(&homes.config, root, None, JdkRole::Spring, None)
                .home
                .is_none()
        {
            return None;
        }
        homes.spring = spring;
        homes.excluded_roots = excluded_roots();
        Some(homes)
    }

    pub(crate) fn discover(mut self, root: &Path) -> Installations {
        let mut installations = Installations::default();
        self.excluded_roots.push(root.to_owned());
        let hidden = catalog::hidden_homes(&self.config, &self.excluded_roots);
        let role = if self.spring {
            JdkRole::Spring
        } else {
            JdkRole::Jdtls
        };
        if let Some(home) = resolve_jdk(&self.config, root, None, role, None).home {
            installations.launcher_override = Some(
                inspect_jdk(&home, &self.excluded_roots)
                    .and_then(|jdk| {
                        anyhow::ensure!(
                            !hidden.contains(&jdk.home),
                            i18n::t("This JDK is hidden.")
                        );
                        check_compatibility(&jdk, role, None)?;
                        Ok(jdk.home)
                    })
                    .map_err(|err| {
                        let detail = format!("{} ({}): {err}", role.key(), home.display());
                        if role == JdkRole::Jdtls {
                            format!("{} {detail}", jdt_launcher_hint())
                        } else {
                            detail
                        }
                    }),
            );
        }
        if self.spring {
            return installations;
        }
        installations
            .excluded_agent_roots
            .clone_from(&self.excluded_roots);
        for root in &self.excluded_roots {
            if let Ok(path) = root.canonicalize() {
                let real = SanitizedPath::new(&path).as_path();
                if real != root {
                    installations.excluded_agent_roots.push(real.to_path_buf());
                }
            }
        }
        if let Some(launcher) = self.launcher {
            installations.register(&launcher, &self.excluded_roots, &hidden, Some(25));
        }
        for (version, home) in self.runtimes {
            if version != 25 {
                installations.register(&home, &self.excluded_roots, &hidden, Some(version));
            }
        }
        installations.bind_sdks(&self.config, root, &self.excluded_roots, &hidden);
        for (path, source) in catalog::candidates().into_iter().chain(
            self.config
                .homes
                .into_iter()
                .flatten()
                .map(|home| (PathBuf::from(home), JdkSource::Manual)),
        ) {
            // Installing an update is separate from selecting it. A newly
            // downloaded JDK must not displace the active VM on the next scan.
            if source == JdkSource::Managed {
                continue;
            }
            installations.register(
                &path,
                &self.excluded_roots,
                &hidden,
                (source == JdkSource::Bundled).then_some(25),
            );
        }
        installations
    }

    pub fn analysis_properties(self, root: &Path) -> BTreeMap<String, String> {
        let homes = self.discover(root);
        let mut properties = BTreeMap::new();
        for (version, home) in homes.runtime_mappings() {
            if version <= 22
                && let Some(path) = home.to_str()
            {
                properties.insert(format!("luma.jdk.{version}"), path.to_owned());
            }
        }
        let gradle = env::var_os("GRADLE_USER_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".gradle"));
        let maven = env::var_os("MAVEN_REPO_LOCAL")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".m2/repository"));
        for (key, path) in [
            ("luma.maven.repository", maven),
            (
                "luma.gradle.cache",
                gradle.join("caches/modules-2/files-2.1"),
            ),
        ] {
            if path.is_absolute()
                && path.is_dir()
                && let Ok(path) = path.canonicalize()
                && let Some(path) = SanitizedPath::new(&path).as_path().to_str()
            {
                properties.insert(key.to_owned(), path.to_owned());
            }
        }
        properties
    }
}

impl Installations {
    fn register(
        &mut self,
        home: &Path,
        roots: &[PathBuf],
        hidden: &BTreeSet<PathBuf>,
        expected: Option<u32>,
    ) {
        if let Ok(jdk) = inspect_jdk(home, roots)
            && expected.is_none_or(|expected| expected == jdk.major)
            && !hidden.contains(&jdk.home)
            && check_compatibility(&jdk, JdkRole::Project, None).is_ok()
        {
            self.homes.entry(jdk.major).or_insert(jdk.home);
        }
    }

    fn bind_sdks(
        &mut self,
        config: &JdkSettingsContent,
        root: &Path,
        excluded_roots: &[PathBuf],
        hidden: &BTreeSet<PathBuf>,
    ) {
        let verified = |role, module: Option<&Path>| {
            let selected = resolve_jdk(config, root, module, role, None);
            if let Some(directory) = module
                && !matches!(selected.origin, Some(JdkOrigin::Module(ref owner)) if owner == directory)
            {
                return None;
            }
            let jdk = inspect_jdk(selected.home.as_deref()?, excluded_roots).ok()?;
            if hidden.contains(&jdk.home)
                || compatibility_issue(&jdk, role, selected.language_level).is_some()
            {
                return None;
            }
            Some((jdk.major, jdk.home))
        };
        self.project_sdk = verified(JdkRole::Project, None);
        if let Some(modules) =
            catalog::project_settings(config, root).and_then(|p| p.modules.as_ref())
        {
            for (key, binding) in modules {
                if binding.sdk.is_some()
                    && let Some((version, home)) = verified(JdkRole::Module, Some(&root.join(key)))
                {
                    self.module_sdks.entry(version).or_insert(home);
                }
            }
        }
    }

    fn runtime_mappings(&self) -> BTreeMap<u32, PathBuf> {
        // JDT has one slot per JavaSE version. Explicit bindings may include JDK 25,
        // but the automatically chosen launcher must not become a project default.
        let mut mappings: BTreeMap<_, _> = self
            .homes
            .range(..25)
            .map(|(&version, home)| (version, home.clone()))
            .collect();
        mappings.extend(self.module_sdks.clone());
        mappings.extend(self.project_sdk.clone());
        mappings.retain(|_, home| home.to_str().is_some());
        mappings
    }

    pub(crate) fn launcher(&self) -> Result<&Path> {
        if let Some(result) = &self.launcher_override {
            return result
                .as_deref()
                .map_err(|message| anyhow::anyhow!("{message}"));
        }
        self.homes
            .get(&25)
            .map(PathBuf::as_path)
            .context(jdt_launcher_hint())
    }

    pub(crate) fn configure_binary(&self, binary: &mut lsp::LanguageServerBinary) -> Result<()> {
        let home = self.launcher()?;
        // An agent executes in the server VM before any document request.
        // Project dependencies are only data for the inspection UI.
        if !self.excluded_agent_roots.is_empty() {
            for argument in binary.arguments.iter().filter_map(|s| s.to_str()) {
                let Some(value) = argument
                    .strip_prefix("--jvm-arg=")
                    .unwrap_or(argument)
                    .strip_prefix("-javaagent:")
                else {
                    continue;
                };
                let jar = Path::new(value.split_once('=').map_or(value, |(jar, _)| jar));
                let message =
                    i18n::t("Choose a Java agent outside open worktrees in user settings.");
                anyhow::ensure!(jar.is_absolute(), "{message}");
                let resolved = jar.canonicalize().ok().context(message)?;
                let canonical = SanitizedPath::new(&resolved).as_path();
                anyhow::ensure!(
                    canonical.is_file()
                        && !self
                            .excluded_agent_roots
                            .iter()
                            .any(|root| jar.starts_with(root) || canonical.starts_with(root)),
                    "{message}"
                );
            }
        }
        configure_environment(binary.env.get_or_insert_default(), home)?;
        // An absolute Java executable would otherwise bypass PATH. Preserve extension proxies.
        if binary
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("java") || name.eq_ignore_ascii_case("java.exe")
            })
        {
            binary.path = home
                .join("bin")
                .join(format!("java{}", env::consts::EXE_SUFFIX));
        }
        Ok(())
    }

    pub(crate) fn merge_runtimes(&self, settings: &mut Value) {
        let project_version = self.project_sdk.as_ref().map(|(version, _)| *version);
        let mut bound = BTreeMap::new();
        let runtimes = self
            .runtime_mappings()
            .into_iter()
            .map(|(version, home)| {
                let name = runtime_name(version);
                let mut entry = json!({"name":name, "path":home});
                let is_project = project_version == Some(version);
                if is_project || self.module_sdks.contains_key(&version) {
                    entry["default"] = Value::Bool(is_project);
                    bound.insert(name, (home, is_project));
                }
                entry
            })
            .collect();
        copy_runtimes(settings, &Value::Array(runtimes));
        if bound.is_empty() {
            return;
        }
        if let Some(values) = settings
            .pointer_mut("/java/configuration/runtimes")
            .and_then(Value::as_array_mut)
        {
            for runtime in values {
                if let Some((home, is_project)) = runtime
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|name| bound.get(name))
                {
                    runtime["path"] = json!(home);
                    if project_version.is_some() {
                        runtime["default"] = Value::Bool(*is_project);
                    }
                } else if project_version.is_some()
                    && let Some(obj) = runtime.as_object_mut()
                {
                    obj.remove("default");
                }
            }
        }
    }
}

pub(crate) fn initialize_runtimes(
    config: &JdkSettingsContent,
    root: &Path,
    settings: &mut Value,
    source: &Value,
    excluded_roots: &[PathBuf],
) {
    copy_runtimes(settings, source);
    let project = catalog::project_settings(config, root);
    if config.default.is_none() && project.is_none_or(|p| p.sdk.is_none() && p.modules.is_none()) {
        return;
    }
    let Some(source) = source.as_array().filter(|entries| !entries.is_empty()) else {
        return;
    };
    // The workspace mappings use verified homes, while a binding may name a bundle or a link.
    // Do not replace initialization options if the binding changed after discovery.
    let mut roots = excluded_roots.to_vec();
    roots.push(root.to_owned());
    let mut bindings = Installations::default();
    bindings.bind_sdks(config, root, &roots, &catalog::hidden_homes(config, &roots));
    let matches_source = |version, home: &Path, is_project: bool| {
        let name = runtime_name(version);
        source.iter().any(|item| {
            item.get("name").and_then(Value::as_str) == Some(name.as_str())
                && item.get("path").and_then(Value::as_str).map(Path::new) == Some(home)
                && (!is_project || item.get("default").and_then(Value::as_bool) == Some(true))
        })
    };
    bindings
        .module_sdks
        .retain(|version, home| matches_source(*version, home, false));
    bindings.project_sdk = bindings
        .project_sdk
        .filter(|(version, home)| matches_source(*version, home, true));
    bindings.merge_runtimes(settings);
}

pub(crate) fn copy_runtimes(settings: &mut Value, source: &Value) {
    let Some(source) = source.as_array().filter(|values| !values.is_empty()) else {
        return;
    };
    let mut current = settings;
    for key in ["java", "configuration"] {
        let Some(object) = current.as_object_mut() else {
            return;
        };
        current = object.entry(key).or_insert_with(|| json!({}));
    }
    let Some(config) = current.as_object_mut() else {
        return;
    };
    let Some(runtimes) = config
        .entry("runtimes")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return;
    };
    for candidate in source {
        if candidate.get("name").is_some()
            && !runtimes
                .iter()
                .any(|entry| entry.get("name") == candidate.get("name"))
        {
            runtimes.push(candidate.clone());
        }
    }
}

// The Java extension prefers java_home from merged worktree settings over JAVA_HOME.
// Only the host can select the launch VM. Project runtimes remain in the settings.
pub fn remove_launcher_override(settings: &mut Option<Value>) {
    if let Some(config) = settings.as_mut().and_then(Value::as_object_mut) {
        config.remove("java_home");
        if let Some(java) = config.get_mut("java").and_then(Value::as_object_mut) {
            java.remove("home");
        }
    }
}

pub fn java_extension_settings(settings: &mut Option<Value>, cx: &App) {
    remove_launcher_override(settings);
    let user = ProjectSettings::get_global(cx)
        .lsp
        .get(&JDTLS)
        .and_then(|s| s.settings.as_ref());
    limit_lombok_agent(settings, user);
}

fn limit_lombok_agent(settings: &mut Option<Value>, user: Option<&Value>) {
    if let Some(values) = settings.as_mut().and_then(Value::as_object_mut) {
        values.remove("lombok_jar");
        if let Some(jar) = user
            .and_then(|s| s.get("lombok_jar"))
            .and_then(Value::as_str)
        {
            values.insert("lombok_jar".to_owned(), Value::String(jar.to_owned()));
        }
        if user
            .and_then(|s| {
                s.get("lombok_support")
                    .or_else(|| s.pointer("/java/jdt/ls/lombokSupport/enabled"))
            })
            .and_then(Value::as_bool)
            == Some(false)
        {
            values.insert("lombok_support".to_owned(), Value::Bool(false));
        }
    }
}

pub(crate) fn isolate_jdt_metadata(binary: &mut lsp::LanguageServerBinary) {
    // A generated .classpath can inject M2E containers into offline Sonar analysis
    // even in a Maven project which never had Eclipse descriptors.
    const KEY: &str = "-Djava.import.generatesMetadataFilesAtProjectRoot";
    if binary
        .arguments
        .iter()
        .filter_map(|argument| argument.to_str())
        .any(|argument| {
            let value = argument.strip_prefix("--jvm-arg=").unwrap_or(argument);
            value == KEY || value.starts_with(&format!("{KEY}="))
        })
    {
        return;
    }
    let Some(name) = binary.path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let argument = match name.to_ascii_lowercase().as_str() {
        "java" | "java.exe" => format!("{KEY}=false"),
        "jdtls" | "jdtls.cmd" | "jdtls.bat" => format!("--jvm-arg={KEY}=false"),
        _ => return,
    };
    binary.arguments.insert(0, argument.into());
}

pub(crate) fn configure_environment(
    environment: &mut HashMap<String, String>,
    home: &Path,
) -> Result<()> {
    let home_string = home.to_str().context("Invalid Java runtime path")?;
    let bin = home.join("bin");
    #[cfg(windows)]
    {
        let path = environment.remove("PATH").or_else(|| {
            environment
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.clone())
        });
        environment.retain(|key, _| {
            !key.eq_ignore_ascii_case("JAVA_HOME") && !key.eq_ignore_ascii_case("PATH")
        });
        if let Some(path) = path {
            environment.insert("PATH".into(), path);
        }
    }
    for key in [
        "CLASSPATH",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "JDK_JAVA_OPTIONS",
    ] {
        // The process API also inherits the app's environment for keys absent from this map.
        if environment.contains_key(key) || env::var_os(key).is_some() {
            environment.insert(key.to_owned(), String::new());
        }
    }
    let path = environment
        .get("PATH")
        .map(String::as_str)
        .unwrap_or_default();
    let joined = env::join_paths(std::iter::once(bin.clone()).chain(
        env::split_paths(path).filter(|entry| !entry.as_os_str().is_empty() && entry != &bin),
    ))?;
    environment.insert(
        "PATH".into(),
        joined
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid JDT LS PATH"))?,
    );
    environment.insert("JAVA_HOME".into(), home_string.to_owned());
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    pub(crate) fn jdk(home: &Path, version: &str) -> Result<PathBuf> {
        fs::create_dir_all(home.join("bin"))?;
        let platform = home.join(if version.starts_with("1.8") {
            "jre/lib/rt.jar"
        } else {
            "lib/modules"
        });
        fs::create_dir_all(platform.parent().context("platform directory")?)?;
        fs::write(platform, "platform")?;
        fs::write(
            home.join("release"),
            format!("JAVA_VERSION=\"{version}\"\n"),
        )?;
        for command in ["java", "javac"] {
            let tool = home
                .join("bin")
                .join(format!("{command}{}", env::consts::EXE_SUFFIX));
            fs::write(&tool, "launcher")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(SanitizedPath::new(&home.canonicalize()?)
            .as_path()
            .to_owned())
    }

    #[test]
    fn java_service_roles_only_match_known_launchers() {
        assert_eq!(java_service_role(&JDTLS), Some(JdkRole::Jdtls));
        for name in [
            "spring-boot",
            "spring-boot-ls",
            "spring-boot-language-server",
            "spring-tools",
            "springboot",
        ] {
            assert_eq!(
                java_service_role(&LanguageServerName::new_static(name)),
                Some(JdkRole::Spring)
            );
        }
        for name in ["spring", "springboot-fork", "jdtls-other", "java"] {
            assert_eq!(
                java_service_role(&LanguageServerName::new_static(name)),
                None
            );
        }
    }

    #[test]
    fn preview_and_jdt_use_one_verified_home_per_version() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let launcher = jdk(&base.path().join("launcher"), "25")?;
        let bundle = base.path().join("module.jdk");
        let first = jdk(&bundle.join("Contents/Home"), "17.0.1")?;
        let second = jdk(&base.path().join("other"), "17.0.2")?;
        let project = jdk(&base.path().join("default"), "17.0.3")?;
        let mut config = JdkSettingsContent::default();
        config.assign(&root, None, "jdtls", None, Some(&launcher))?;
        config.assign(&root, Some(&root.join("z")), "module", None, Some(&second))?;
        config.assign(&root, Some(&root.join("a")), "module", None, Some(&bundle))?;
        let homes = |config: &JdkSettingsContent| JavaHomes {
            config: config.clone(),
            runtimes: vec![(17, second.clone())],
            ..Default::default()
        };
        for (selection, expected) in [(None, &first), (Some(project.as_path()), &project)] {
            config.assign(&root, None, "sdk", None, selection)?;
            let preview = homes(&config).project_preview(&root);
            assert_eq!(preview.jdt_launcher.as_ref(), Some(&launcher));
            assert_eq!(preview.project_sdk.as_deref(), selection);
            assert_eq!(preview.runtimes.get(&17), Some(expected));
            assert!(!preview.runtimes.contains_key(&25));
            let mut workspace = json!({});
            homes(&config)
                .discover(&root)
                .merge_runtimes(&mut workspace);
            let source = workspace
                .pointer("/java/configuration/runtimes")
                .context("JDT mappings")?;
            let mut initial = json!({"java":{"configuration":{"runtimes":[
                {"name":"JavaSE-17","path":"stale"}
            ]}}});
            initialize_runtimes(&config, &root, &mut initial, source, &[]);
            for settings in [&workspace, &initial] {
                let mapped: Vec<_> = settings
                    .pointer("/java/configuration/runtimes")
                    .and_then(Value::as_array)
                    .context("verified runtime")?
                    .iter()
                    .filter(|item| item["name"] == "JavaSE-17")
                    .collect();
                assert_eq!(mapped.len(), 1);
                let mapping = mapped.first().context("JavaSE-17")?;
                assert_eq!(mapping["path"], json!(expected));
                assert_eq!(mapping["default"] == true, selection.is_some());
            }
        }
        Ok(())
    }

    #[test]
    fn preview_never_substitutes_an_invalid_explicit_binding() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let other = base.path().join("neighbor");
        let fallback = jdk(&base.path().join("fallback"), "25")?;
        let local = jdk(&root.join("jdk"), "25")?;
        let neighbor = jdk(&other.join("jdk"), "25")?;
        let hidden = jdk(&base.path().join("hidden"), "25")?;
        let missing = base.path().join("missing");
        let mut config = JdkSettingsContent::default();
        config.set_default(Some(&fallback))?;
        config.remove(&hidden)?;
        for invalid in [&local, &neighbor, &hidden, &missing] {
            config.assign(&root, None, "jdtls", None, Some(invalid))?;
            config.assign(&root, None, "sdk", None, Some(invalid))?;
            let preview = JavaHomes {
                config: config.clone(),
                launcher: Some(fallback.clone()),
                excluded_roots: vec![other.clone()],
                ..Default::default()
            }
            .project_preview(&root);
            assert_eq!(preview.project_sdk, None);
            assert_eq!(preview.jdt_launcher, None);
            assert!(!preview.runtimes.contains_key(&25));
        }
        config.assign(&root, None, "jdtls", None, None)?;
        config.assign(&root, None, "sdk", None, None)?;
        let preview = JavaHomes {
            config,
            launcher: Some(fallback.clone()),
            ..Default::default()
        }
        .project_preview(&root);
        assert_eq!(preview.jdt_launcher.as_ref(), Some(&fallback));
        assert_eq!(preview.project_sdk.as_ref(), Some(&fallback));
        assert_eq!(preview.runtimes.get(&25), Some(&fallback));
        Ok(())
    }

    #[test]
    fn initialization_does_not_promote_worktree_or_replaced_bindings() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("project");
        let other = base.path().join("neighbor");
        let source = jdk(&base.path().join("source"), "17")?;
        let replacement = jdk(&base.path().join("replacement"), "17")?;
        let local = jdk(&root.join("jdk"), "17")?;
        let neighbor = jdk(&other.join("jdk"), "17")?;
        let mut config = JdkSettingsContent::default();
        for (bound, reported) in [
            (&local, &local),
            (&neighbor, &neighbor),
            (&replacement, &source),
        ] {
            config.assign(&root, Some(&root.join("app")), "module", None, Some(bound))?;
            let runtimes = json!([{"name":"JavaSE-17","path":reported}]);
            let original = json!({"java":{"configuration":{"runtimes":[
                {"name":"JavaSE-17","path":"retained"}
            ]}}});
            let mut initial = original.clone();
            initialize_runtimes(
                &config,
                &root,
                &mut initial,
                &runtimes,
                std::slice::from_ref(&other),
            );
            assert_eq!(initial, original);
        }
        Ok(())
    }

    #[test]
    fn java_inspections_keep_jdt_metadata_out_of_the_offline_classpath() {
        let setting = "-Djava.import.generatesMetadataFilesAtProjectRoot=false";
        for (path, expected) in [
            ("jdk/bin/java", setting.to_string()),
            ("java.exe", setting.to_string()),
            ("jdtls", format!("--jvm-arg={setting}")),
        ] {
            let mut binary = lsp::LanguageServerBinary {
                path: path.into(),
                arguments: vec!["-jar".into(), "launcher.jar".into()],
                env: None,
            };
            isolate_jdt_metadata(&mut binary);
            isolate_jdt_metadata(&mut binary);
            assert_eq!(binary.arguments.len(), 3);
            assert_eq!(
                binary
                    .arguments
                    .first()
                    .and_then(|argument| argument.to_str()),
                Some(expected.as_str())
            );
            let explicit = expected.replace("false", "true");
            binary.arguments = vec![explicit.clone().into()];
            isolate_jdt_metadata(&mut binary);
            assert_eq!(binary.arguments, vec![std::ffi::OsString::from(explicit)]);
        }
        let mut proxy = lsp::LanguageServerBinary {
            path: "custom-proxy".into(),
            arguments: vec![],
            env: None,
        };
        isolate_jdt_metadata(&mut proxy);
        assert!(proxy.arguments.is_empty());
    }

    #[test]
    fn java_runtime_rejects_incomplete_candidates_before_bundle() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let partial = jdk(&temp.path().join("partial"), "25")?;
        fs::remove_file(partial.join("lib/modules"))?;
        let mut installations = Installations::default();
        let hidden = BTreeSet::new();
        installations.register(&partial, std::slice::from_ref(&root), &hidden, Some(25));
        let error = installations.launcher().expect_err("incomplete JDK");
        assert_eq!(error.to_string(), jdt_launcher_hint());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let damaged = jdk(&temp.path().join("damaged"), "25")?;
            fs::set_permissions(damaged.join("bin/java"), fs::Permissions::from_mode(0o644))?;
            installations.register(&damaged, std::slice::from_ref(&root), &hidden, Some(25));
            assert!(installations.launcher().is_err());
        }
        Ok(())
    }

    #[test]
    fn java_runtime_masks_only_startup_settings() {
        let mut config = Some(
            json!({"java_home":"jdk8","java":{"home":"jdk17","format":{"enabled":true}},"lombok_support":false}),
        );
        remove_launcher_override(&mut config);
        assert_eq!(
            config,
            Some(json!({"java":{"format":{"enabled":true}},"lombok_support":false}))
        );
    }

    #[test]
    fn annotation_processing_only_accepts_user_lombok_agent_settings() {
        let mut settings = Some(
            json!({"lombok_jar":"./local.jar","lombok_support":true,"java":{"format":{"enabled":false}}}),
        );
        limit_lombok_agent(&mut settings, None);
        assert!(
            settings
                .as_ref()
                .and_then(|s| s.get("lombok_jar"))
                .is_none()
        );
        let user = json!({"lombok_jar":"/tools/lombok.jar","lombok_support":false});
        limit_lombok_agent(&mut settings, Some(&user));
        assert_eq!(
            settings,
            Some(
                json!({"lombok_jar":"/tools/lombok.jar","lombok_support":false,"java":{"format":{"enabled":false}}})
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn annotation_processing_rejects_worktree_agents_via_aliases() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = jdk(&root.join("server"), "25.0.5")?;
        let project = root.join("project");
        fs::create_dir(&project)?;
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&project, &alias)?;
        let jar = project.join("lombok.jar");
        fs::write(&jar, "test data only")?;
        let mut installations = JavaHomes {
            launcher: Some(home.clone()),
            ..Default::default()
        }
        .discover(&alias);
        installations.launcher_override = Some(Ok(home));
        for arg in [
            format!("-javaagent:{}", jar.display()),
            format!(
                "--jvm-arg=-javaagent:{}",
                alias.join("lombok.jar").display()
            ),
            "-javaagent:relative.jar".to_owned(),
        ] {
            let mut binary = lsp::LanguageServerBinary {
                path: "jdtls".into(),
                arguments: vec![arg.into()],
                env: None,
            };
            assert!(installations.configure_binary(&mut binary).is_err());
        }
        Ok(())
    }

    #[test]
    fn java_runtime_launcher_is_independent_and_rejects_worktree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let old = jdk(&temp.path().join("java8"), "1.8.0_514")?;
        let fake = jdk(&root.join("jdk"), "25.0.5")?;
        let root = root.canonicalize()?;
        let bundle = jdk(&temp.path().join("bundle"), "25.0.5")?;
        let mut installations = Installations::default();
        let hidden = BTreeSet::new();
        installations.register(&old, std::slice::from_ref(&root), &hidden, None);
        installations.register(&fake, std::slice::from_ref(&root), &hidden, None);
        assert!(installations.launcher().is_err());
        installations.register(&bundle, std::slice::from_ref(&root), &hidden, Some(25));
        let selected = installations.launcher()?;
        assert_eq!(selected, bundle);
        for executable in ["java", "old/bin/java", "old/bin/java.exe", "jdtls-proxy"] {
            let mut command = lsp::LanguageServerBinary {
                path: executable.into(),
                arguments: Default::default(),
                env: Some(HashMap::from_iter([(
                    "JAVA_TOOL_OPTIONS".into(),
                    "-Xmx32m".into(),
                )])),
            };
            installations.configure_binary(&mut command)?;
            if executable == "jdtls-proxy" {
                assert_eq!(command.path, Path::new(executable));
            } else {
                assert_eq!(
                    command.path,
                    bundle
                        .join("bin")
                        .join(format!("java{}", env::consts::EXE_SUFFIX))
                );
            }
            assert_eq!(
                command
                    .env
                    .as_ref()
                    .and_then(|e| e.get("JAVA_TOOL_OPTIONS"))
                    .map(String::as_str),
                Some("")
            );
        }
        let mut environment = HashMap::from_iter([("JAVA_HOME".into(), old.display().to_string())]);
        configure_environment(&mut environment, selected)?;
        assert_eq!(
            environment.get("JAVA_HOME"),
            bundle.to_str().map(str::to_owned).as_ref()
        );
        assert_eq!(
            environment
                .get("PATH")
                .and_then(|path| env::split_paths(path).next()),
            Some(bundle.join("bin"))
        );
        let mut settings = json!({});
        installations.merge_runtimes(&mut settings);
        assert_eq!(
            settings.pointer("/java/configuration/runtimes/0/path"),
            Some(&json!(old))
        );
        Ok(())
    }

    #[test]
    fn java_runtime_keeps_explicit_mapping_and_rejects_wrong_major() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        let jdk17 = jdk(&temp.path().join("java17"), "17.0.15")?;
        let mut installations = Installations::default();
        let hidden = BTreeSet::new();
        installations.register(&jdk17, std::slice::from_ref(&root), &hidden, Some(25));
        assert!(installations.launcher().is_err());
        installations.register(&jdk17, std::slice::from_ref(&root), &hidden, None);
        let mut settings =
            json!({"java":{"configuration":{"runtimes":[{"name":"JavaSE-17","path":"explicit"}]}}});
        let original = settings.clone();
        installations.merge_runtimes(&mut settings);
        assert_eq!(settings, original);
        Ok(())
    }
}
