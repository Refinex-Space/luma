use super::{BootConfig, BootKey, BootMode, BootOptionOrder, BootOrigin};
use crate::{WorktreeId, debugger::java};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
};
use util::paths::SanitizedPath;

const LIMIT: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    name: String,
    module: String,
    main: String,
    config: BootConfig,
    #[serde(default)]
    required: Vec<String>,
}

#[derive(Default, Clone)]
pub(super) struct Settings {
    pub(super) entries: BTreeMap<BootKey, BootConfig>,
    pub(super) required: BTreeMap<BootKey, Vec<String>>,
    pub(super) fingerprint: Option<[u8; 32]>,
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name == name.trim()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || " _-$.".contains(ch))
}

fn valid_variable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
        && !name.to_ascii_uppercase().starts_with("MVNW_")
        && !name.to_ascii_uppercase().starts_with("DYLD_")
        && !name.to_ascii_uppercase().starts_with("LD_")
        && !matches!(
            name.to_ascii_uppercase().as_str(),
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "ZDOTDIR"
                | "BASH_ENV"
                | "ENV"
                | "SHELL"
                | "COMSPEC"
                | "PATHEXT"
                | "JAVA_OPTS"
                | "JAVACMD"
                | "M2_HOME"
                | "LUMA_BOOT_REQUEST"
                | "MAVEN_BASEDIR"
                | "LUMA_BOOT_JAVA_HOME"
                | "MAVEN_ARGS"
                | "MAVEN_OPTS"
                | "MAVEN_CONFIG"
                | "MAVEN_USER_HOME"
                | "MAVEN_HOME"
                | "MAVEN_PROJECTBASEDIR"
                | "GRADLE_OPTS"
                | "GRADLE_USER_HOME"
                | "GRADLE_HOME"
                | "JAVA_HOME"
                | "JAVA_TOOL_OPTIONS"
                | "JDK_JAVA_OPTIONS"
                | "_JAVA_OPTIONS"
                | "CLASSPATH"
        )
}

fn valid_profile(profile: &str) -> bool {
    !profile.is_empty()
        && profile.len() <= 128
        && profile
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_.+@".contains(ch))
}

pub(super) fn validate(config: &BootConfig, main: &str) -> Result<()> {
    ensure!(
        config.env.len() <= 128
            && config.env.iter().all(|(name, value)| valid_variable(name)
                && value.len() <= 8192
                && !value.contains(['\0', '\r', '\n'])),
        "Invalid or reserved Spring Boot environment variable"
    );
    ensure!(
        config.profiles.len() <= 64 && config.profiles.iter().all(|profile| valid_profile(profile)),
        "Invalid Spring profile"
    );
    ensure!(
        config.jdk.as_ref().is_none_or(|path| path.is_absolute()),
        "Choose an absolute JDK home"
    );
    ensure!(
        config.cwd.as_ref().is_none_or(|path| path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))),
        "Choose a working directory relative to this worktree"
    );
    ensure!(
        config.management_port != Some(0),
        "Use a management port between 1 and 65535"
    );
    super::monitor::validate_health_path(&config.health_path)?;
    ensure!(
        config.args.len() + config.vm_args.len() <= 256
            && config
                .args
                .iter()
                .chain(&config.vm_args)
                .map(String::len)
                .sum::<usize>()
                <= 65536,
        "Too many Spring Boot arguments"
    );
    for arg in config.args.iter().chain(&config.vm_args) {
        ensure!(
            !arg.starts_with("-Dluma.boot.run") && !arg.starts_with('@'),
            "Reserved Spring Boot argument"
        );
        let flag = arg
            .strip_prefix("-D")
            .or_else(|| arg.strip_prefix("--"))
            .unwrap_or_default()
            .split('=')
            .next()
            .unwrap_or_default();
        ensure!(
            (config.port.is_none() || flag != "server.port")
                && (config.profiles.is_empty() || flag != "spring.profiles.active"),
            "Set the port or profiles in one place only"
        );
    }
    if !config.profiles.is_empty() {
        ensure!(
            !config.env.contains_key("SPRING_PROFILES_ACTIVE"),
            "Set Spring profiles in one place only"
        );
    }
    ensure!(
        config.port.is_none() || !config.env.contains_key("SERVER_PORT"),
        "Set the server port in one place only"
    );
    let scenario = java::scenario(
        String::new(),
        serde_json::json!({
            "request":"launch","mainClass":main,"vmArgs":config.vm_args,"args":config.args,"env":config.env
        }),
    );
    java::validate_scenario(&scenario)?;
    Ok(())
}

fn variable(value: &str) -> Option<&str> {
    value
        .strip_prefix("${")?
        .strip_suffix('}')
        .filter(|name| valid_variable(name))
}

pub(super) fn expand(config: &BootConfig) -> Result<BootConfig> {
    let mut resolved = config.clone();
    for (key, value) in &mut resolved.env {
        if value.is_empty() {
            *value = std::env::var(key)
                .map_err(|_| anyhow::anyhow!("Missing environment variable {key}"))?;
        }
    }
    for arg in resolved.args.iter_mut().chain(&mut resolved.vm_args) {
        let (prefix, value) = arg
            .split_once('=')
            .map_or(("", arg.as_str()), |(prefix, value)| {
                (&arg[..=prefix.len()], value)
            });
        if value.contains("${") {
            let key = variable(value)
                .context("Use a single environment variable reference as the argument value")?;
            let value = resolved
                .env
                .get(key)
                .context("List the referenced variable in Environment first")?;
            *arg = format!("{prefix}{value}");
        }
    }
    Ok(resolved)
}

// Only a small set of non-secret literals is portable. Unknown argument values
// can still be supplied for a single run, or persisted as explicit references.
fn portable(arg: &str, config: &BootConfig) -> bool {
    let (option, value) = arg.split_once('=').unwrap_or(("", arg));
    if let Some(name) = variable(value) {
        return config.env.contains_key(name)
            && (option.is_empty()
                || option.starts_with('-')
                    && option
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || b"-_.".contains(&ch)));
    }
    if option.is_empty() {
        return matches!(
            value,
            "-ea" | "-da" | "--enable-preview" | "--debug" | "--trace"
        ) || ["-Xms", "-Xmx", "-Xss"].iter().any(|prefix| {
            value.strip_prefix(prefix).is_some_and(|size| {
                !size.is_empty()
                    && size
                        .bytes()
                        .all(|ch| ch.is_ascii_digit() || b"mMgGkK".contains(&ch))
            })
        });
    }
    if option == "-XX:ActiveProcessorCount" {
        return value.parse::<u16>().is_ok();
    }
    let key = option
        .strip_prefix("-D")
        .or_else(|| option.strip_prefix("--"))
        .unwrap_or_default();
    match key {
        "server.port" | "management.server.port" => value.parse::<u16>().is_ok(),
        "java.awt.headless"
        | "spring.main.lazy-initialization"
        | "spring.jmx.enabled"
        | "spring.main.log-startup-info" => matches!(value, "true" | "false"),
        "spring.application.name"
        | "spring.profiles.active"
        | "spring.main.banner-mode"
        | "spring.main.web-application-type"
        | "server.address"
        | "file.encoding"
        | "user.language"
        | "user.timezone"
        | "logging.level.root"
        | "server.servlet.context-path"
        | "management.endpoints.web.base-path" => {
            value.len() <= 256
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "-_./,+".contains(ch))
        }
        _ => false,
    }
}

impl BootConfig {
    /// Return only the editable command-line fields. Environment values
    /// belong to the project editor and must never be imported into Services.
    pub fn application_fields(scenario: &task::DebugScenario) -> Option<Self> {
        if !java::is_application(scenario) || java::validate_scenario(scenario).is_err() {
            return None;
        }
        let value = &scenario.config;
        let mut config = BootConfig {
            mode: BootMode::Java,
            stop_on_entry: value["stopOnEntry"] == true,
            cwd: value["cwd"].as_str().map(PathBuf::from),
            args: serde_json::from_value(
                value
                    .get("args")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
            )
            .ok()?,
            vm_args: serde_json::from_value(
                value
                    .get("vmArgs")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
            )
            .ok()?,
            ..Default::default()
        };
        // Only lift flags from the layer where the Boot launcher would put
        // them back. Moving a system property into program arguments changes
        // precedence in the Spring environment.
        // A blank editor means "inherit". Explicitly clearing profiles, or
        // passing a noncanonical value, must survive a save as a raw argument.
        let unique = |args: &[String], prefix: &str| {
            let mut indices = args
                .iter()
                .enumerate()
                .filter_map(|(index, value)| value.starts_with(prefix).then_some(index));
            let index = indices.next()?;
            indices.next().is_none().then_some(index)
        };
        if let Some(index) = unique(&config.vm_args, "-Dspring.profiles.active=")
            && let Some((_, profiles)) = config.vm_args.get(index)?.split_once('=')
            && profiles.split(',').all(valid_profile)
            && profiles.split(',').count() <= 64
        {
            config.order.profiles = (index + 1 < config.vm_args.len()).then_some(index);
            config.profiles = profiles.split(',').map(str::to_owned).collect();
            config.vm_args.remove(index);
        }
        if let Some(index) = unique(&config.args, "--server.port=")
            && let Some((_, raw)) = config.args.get(index)?.split_once('=')
            && let Ok(port) = raw.parse::<u16>()
            && raw == port.to_string()
            && !config.args.iter().take(index).any(|arg| arg == "--")
        {
            config.order.port = (index + 1 < config.args.len()).then_some(index);
            config.port = Some(port);
            config.args.remove(index);
        }
        Some(config)
    }

    pub(super) fn restore_arguments(&mut self) {
        if !self.profiles.is_empty() {
            let position = self
                .order
                .profiles
                .unwrap_or(self.vm_args.len())
                .min(self.vm_args.len());
            self.vm_args.insert(
                position,
                format!("-Dspring.profiles.active={}", self.profiles.join(",")),
            );
        }
        if let Some(port) = self.port {
            let position = self
                .order
                .port
                .unwrap_or(self.args.len())
                .min(self.args.len());
            self.args.insert(position, format!("--server.port={port}"));
        }
    }

    pub fn from_application(application: &task::DebugScenario) -> Option<Self> {
        from_scenario(
            application,
            application.config["projectName"].as_str()?,
            application.config["mainClass"].as_str()?,
        )
    }

    pub fn set_application_options(
        application: &mut task::DebugScenario,
        profiles: Vec<String>,
        port: Option<u16>,
        order: BootOptionOrder,
    ) -> Result<()> {
        let values = &application.config;
        let mut config = BootConfig {
            profiles,
            order,
            port,
            args: serde_json::from_value(
                values
                    .get("args")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
            )?,
            vm_args: serde_json::from_value(
                values
                    .get("vmArgs")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
            )?,
            env: serde_json::from_value(
                values
                    .get("env")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            )?,
            ..Default::default()
        };
        validate(
            &config,
            values["mainClass"]
                .as_str()
                .context("Choose a Java main class")?,
        )?;
        config.restore_arguments();
        if !config.profiles.is_empty() {
            application.config["vmArgs"] = serde_json::json!(config.vm_args);
        }
        if config.port.is_some() {
            application.config["args"] = serde_json::json!(config.args);
        }
        Ok(())
    }
}

pub(super) fn from_scenario(
    scenario: &task::DebugScenario,
    module: &str,
    main: &str,
) -> Option<BootConfig> {
    let value = &scenario.config;
    if value["mainClass"] != main
        || value["projectName"] != module
        || value["env"].as_object().is_some_and(|env| !env.is_empty())
    {
        return None;
    }
    let config = BootConfig::application_fields(scenario)?;
    if !config
        .args
        .iter()
        .chain(&config.vm_args)
        .all(|arg| portable(arg, &config))
    {
        return None;
    }
    validate(&config, main).ok()?;
    Some(config)
}

fn directory_path(
    directory: &Path,
    root: &Path,
    roots: &[PathBuf],
    create: bool,
) -> Result<Option<PathBuf>> {
    ensure!(directory.is_absolute(), "Invalid dashboard storage");
    let path = directory.join(format!(
        "{:x}.json",
        Sha256::digest(root.as_os_str().as_encoded_bytes())
    ));
    for worktree in roots {
        let real = worktree.canonicalize()?;
        ensure!(
            !directory.starts_with(worktree)
                && !directory.starts_with(SanitizedPath::new(&real).as_path()),
            "Run configuration storage must be outside all worktrees"
        );
    }
    for parent in directory.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match parent.symlink_metadata() {
            Ok(info) => ensure!(info.is_dir(), "Linked Spring Boot storage"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                match fs::create_dir(parent) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => ensure!(
                        parent.symlink_metadata()?.is_dir(),
                        "Linked storage directory"
                    ),
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    ensure!(
        SanitizedPath::new(&directory.canonicalize()?).as_path() == directory,
        "Linked Spring Boot storage"
    );
    Ok(Some(path))
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        metadata => metadata?,
    };
    ensure!(
        metadata.is_file() && metadata.len() <= LIMIT,
        "Invalid Spring Boot configuration file"
    );
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        ensure!(metadata.nlink() == 1, "Linked Spring Boot configuration");
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let mut bytes = Vec::new();
    options
        .read(true)
        .open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LIMIT,
        "Oversized Spring Boot settings"
    );
    Ok(Some(bytes))
}

pub(super) fn load(
    directory: &Path,
    tree: WorktreeId,
    root: &Path,
    roots: &[PathBuf],
) -> Result<Settings> {
    let Some(path) = directory_path(directory, root, roots, false)? else {
        return Ok(Settings::default());
    };
    let Some(data) = read(&path)? else {
        return Ok(Settings::default());
    };
    let saved: Vec<Saved> = serde_json::from_slice(&data)
        .map_err(|_| anyhow::anyhow!("Invalid saved Spring Boot configurations"))?;
    let mut settings = Settings {
        fingerprint: Some(Sha256::digest(data).into()),
        ..Default::default()
    };
    for item in saved {
        let key = BootKey {
            origin: BootOrigin::Local,
            tree,
            name: item.name,
            module: item.module,
            main: item.main,
        };
        validate(&item.config, &key.main)?;
        ensure!(
            valid_name(&key.name)
                && !settings.entries.contains_key(&key)
                && item.required.iter().all(|name| valid_variable(name))
                && item.config.env.values().all(String::is_empty)
                && item
                    .config
                    .args
                    .iter()
                    .chain(&item.config.vm_args)
                    .all(|arg| portable(arg, &item.config)),
            "Invalid saved Spring Boot configuration"
        );
        if !item.required.is_empty() {
            settings.required.insert(key.clone(), item.required);
        }
        settings.entries.insert(key, item.config);
    }
    Ok(settings)
}

pub(super) fn for_storage(
    config: &BootConfig,
    missing: Option<&Vec<String>>,
) -> (BootConfig, Vec<String>) {
    let mut config = config.clone();
    let mut required = missing
        .into_iter()
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>();
    for (name, value) in &mut config.env {
        if !value.is_empty() {
            required.insert(name.clone());
            value.clear();
        }
    }
    (config, required.into_iter().collect())
}

impl Settings {
    pub(super) fn replace(&mut self, original: &BootKey, target: &BootKey, config: BootConfig) {
        let missing = self
            .required
            .get(original)
            .into_iter()
            .flatten()
            .filter(|name| config.env.get(*name).is_some_and(String::is_empty))
            .cloned()
            .collect::<Vec<_>>();
        if missing.is_empty() {
            self.required.remove(target);
        } else {
            self.required.insert(target.clone(), missing);
        }
        self.entries.insert(target.clone(), config);
    }

    pub(super) fn serialize(&self) -> Result<Vec<u8>> {
        let mut saved = Vec::new();
        for (key, config) in &self.entries {
            ensure!(
                key.origin == BootOrigin::Local,
                "Project launch in local service settings"
            );
            ensure!(
                config
                    .args
                    .iter()
                    .chain(&config.vm_args)
                    .all(|arg| portable(arg, config)),
                "For custom values, use an environment reference such as --option=${{NAME}} and list NAME in Environment"
            );
            let (config, required) = for_storage(config, self.required.get(key));
            saved.push(Saved {
                name: key.name.clone(),
                module: key.module.clone(),
                main: key.main.clone(),
                config,
                required,
            });
        }
        let data = serde_json::to_vec_pretty(&saved)?;
        ensure!(
            data.len() as u64 <= LIMIT,
            "Too many saved Spring Boot configurations"
        );
        Ok(data)
    }
}

pub(super) fn publish(
    directory: &Path,
    root: &Path,
    roots: &[PathBuf],
    old: Option<[u8; 32]>,
    data: &[u8],
    current: impl Fn() -> bool,
) -> Result<[u8; 32]> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SERIAL
        .lock()
        .map_err(|_| anyhow::anyhow!("Spring Boot settings unavailable"))?;
    ensure!(current(), "Spring Boot worktree is no longer trusted");
    let path =
        directory_path(directory, root, roots, true)?.context("Cannot create dashboard storage")?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    ensure!(
        read(&path)?.map(|data| <[u8; 32]>::from(Sha256::digest(data))) == old,
        "Configurations changed. Refresh before saving"
    );
    ensure!(current(), "Spring Boot worktree is no longer trusted");
    if old.is_some() {
        temp.persist(&path)?;
    } else {
        temp.persist_noclobber(&path)?;
    }
    Ok(Sha256::digest(data).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(name: &str) -> BootKey {
        BootKey {
            origin: BootOrigin::Local,
            tree: WorktreeId::from_usize(1),
            module: "orders".into(),
            main: "sample.App".into(),
            name: name.into(),
        }
    }

    #[test]
    fn spring_boundary_project_entries_require_a_separate_local_copy() -> Result<()> {
        let local = key("App");
        let project = BootKey {
            origin: BootOrigin::Project,
            ..local.clone()
        };
        assert_ne!(local, project);
        assert!(local.is_default());
        assert!(!project.is_default());
        assert_eq!(project.local_copy("Another".into()), key("Another"));
        let mut settings = Settings::default();
        settings.entries.insert(project, BootConfig::default());
        assert!(settings.serialize().is_err());
        settings.entries.clear();
        settings.entries.insert(local, BootConfig::default());
        settings.serialize()?;
        Ok(())
    }

    #[test]
    fn spring_application_uses_only_native_configuration_sources() {
        let mut app = java::scenario(
            "Orders".into(),
            serde_json::json!({
                "request":"launch","projectName":"orders","mainClass":"sample.App"
            }),
        );
        app.adapter = "Java".into();
        assert!(from_scenario(&app, "orders", "sample.App").is_none());
    }

    #[test]
    fn spring_application_projects_profile_and_server_options_as_editable_fields() -> Result<()> {
        let scenario = java::scenario(
            "Orders".into(),
            serde_json::json!({
                "request":"launch","projectName":"orders","mainClass":"sample.App",
                "args":["--server.port=8082","--debug"],
                "vmArgs":["-Dspring.profiles.active=dev,qa","-Xmx512m"]
            }),
        );
        let config =
            from_scenario(&scenario, "orders", "sample.App").context("native configuration")?;
        assert_eq!(config.profiles, ["dev", "qa"]);
        assert_eq!(config.port, Some(8082));
        assert_eq!(config.args, ["--debug"]);
        assert_eq!(config.vm_args, ["-Xmx512m"]);
        Ok(())
    }

    #[test]
    fn existing_ide_launch_is_scoped_to_its_main_and_module() {
        let mut scenario = java::scenario(
            "Orders".into(),
            serde_json::json!({
                "request":"launch","projectName":"orders","mainClass":"sample.App",
                "args":["--spring.application.name=orders"],"vmArgs":["-Xmx512m"]
            }),
        );
        let config =
            from_scenario(&scenario, "orders", "sample.App").expect("Compatible IDE configuration");
        assert_eq!(config.vm_args, ["-Xmx512m"]);
        assert_eq!(config.args, ["--spring.application.name=orders"]);
        assert!(from_scenario(&scenario, "other", "sample.App").is_none());
        assert!(from_scenario(&scenario, "orders", "sample.Other").is_none());
        scenario.config["env"] = serde_json::json!({"VARIABLE":"literal"});
        assert!(from_scenario(&scenario, "orders", "sample.App").is_none());
    }

    #[test]
    fn spring_boundary_revoked_publication_cannot_replace_or_delete_saved_configuration()
    -> Result<()> {
        let home = tempfile::tempdir()?;
        let temp = home.path().canonicalize()?;
        let root = temp.join("app");
        fs::create_dir(&root)?;
        let directory = temp.join("settings");
        let roots = std::slice::from_ref(&root);
        let original = key("orders");
        let mut settings = Settings::default();
        settings
            .entries
            .insert(original.clone(), BootConfig::default());
        let saved = publish(
            &directory,
            &root,
            roots,
            None,
            &settings.serialize()?,
            || true,
        )?;
        let mut edited = settings.clone();
        edited
            .entries
            .get_mut(&original)
            .context("definition")?
            .port = Some(0);
        for bytes in [Settings::default().serialize()?, edited.serialize()?] {
            let valid = std::cell::Cell::new(true);
            let attempt = publish(&directory, &root, roots, Some(saved), &bytes, || {
                valid.replace(false)
            });
            assert!(attempt.is_err());
            assert!(load(&directory, original.tree, &root, roots)?.entries == settings.entries);
        }
        Ok(())
    }

    #[test]
    fn resaving_or_copying_never_converts_session_values_to_inheritance() -> Result<()> {
        let home = tempfile::tempdir()?;
        let temp = home.path().canonicalize()?;
        let root = temp.join("worktree");
        fs::create_dir(&root)?;
        let directory = temp.join("outside");
        let roots = std::slice::from_ref(&root);
        let original = key("blue");
        let copy = key("green");
        let mut settings = Settings::default();
        let config = BootConfig {
            profiles: vec!["dev".into()],
            env: BTreeMap::from([
                ("LOCAL_ONLY".into(), "synthetic-marker".into()),
                ("INHERIT".into(), String::new()),
            ]),
            args: vec!["--property=${LOCAL_ONLY}".into()],
            ..Default::default()
        };
        settings.entries.insert(original.clone(), config);
        let data = settings.serialize()?;
        assert!(!std::str::from_utf8(&data)?.contains("synthetic-marker"));
        publish(&directory, &root, roots, None, &data, || true)?;
        let mut loaded = load(&directory, original.tree, &root, roots)?;
        let mut edited = loaded
            .entries
            .get(&original)
            .context("Missing configuration")?
            .clone();
        edited.profiles = vec!["reloaded".into()];
        loaded.replace(&original, &copy, edited.clone());
        loaded.replace(&original, &original, edited.clone());
        for name in [&original, &copy] {
            assert_eq!(
                loaded.required.get(name),
                Some(&vec!["LOCAL_ONLY".to_owned()])
            );
        }
        edited.env.clear();
        edited.args.clear();
        loaded.replace(&copy, &copy, edited);
        assert!(!loaded.required.contains_key(&copy));
        assert!(publish(&directory, &root, roots, None, &data, || true).is_err());
        assert!(publish(&root.join("config"), &root, roots, None, &data, || true).is_err());
        Ok(())
    }

    #[test]
    fn unsafe_launch_fields_are_not_reinterpreted_or_saved() {
        let mut config = BootConfig::default();
        for env in [
            "HOME",
            "LD_PRELOAD",
            "JAVA_TOOL_OPTIONS",
            "MVNW_REPOURL",
            "BASH_ENV",
        ] {
            config.env = BTreeMap::from([(env.into(), "unused".into())]);
            assert!(validate(&config, "s.Main").is_err());
        }
        config.env.clear();
        config.vm_args = vec!["-agentlib:untrusted".into()];
        assert!(validate(&config, "s.Main").is_err());
        config.vm_args.clear();
        config.args = vec!["--password=synthetic-marker".into()];
        let mut settings = Settings::default();
        settings.entries.insert(key("failure"), config);
        assert!(settings.serialize().is_err());
    }
}
