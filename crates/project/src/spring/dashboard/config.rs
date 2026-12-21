use super::{BootConfig, BootKey, BootMode};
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
        && !name.starts_with("IDE · ")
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

pub(super) fn validate(config: &BootConfig, main: &str) -> Result<()> {
    ensure!(
        config.env.len() <= 128
            && config.env.iter().all(|(name, value)| valid_variable(name)
                && value.len() <= 8192
                && !value.contains(['\0', '\r', '\n'])),
        "Invalid or reserved Spring Boot environment variable"
    );
    ensure!(
        config.profiles.len() <= 64
            && config.profiles.iter().all(|profile| {
                !profile.is_empty()
                    && profile.len() <= 128
                    && profile
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "-_.+@".contains(ch))
            }),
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

pub(super) fn from_scenario(
    scenario: &task::DebugScenario,
    module: &str,
    main: &str,
) -> Option<BootConfig> {
    if !matches!(scenario.adapter.as_ref(), "Java (JDT)" | "Java")
        || java::validate_scenario(scenario).is_err()
    {
        return None;
    }
    let value = &scenario.config;
    if value["request"] != "launch"
        || value["mainClass"] != main
        || value["projectName"] != module
        || value["stopOnEntry"] == true
        || value["env"].as_object().is_some_and(|env| !env.is_empty())
    {
        return None;
    }
    let config = BootConfig {
        mode: BootMode::Java,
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
                config
                    .args
                    .iter()
                    .chain(&config.vm_args)
                    .all(|arg| portable(arg, config)),
                "For custom values, use an environment reference such as --option=${{NAME}} and list NAME in Environment"
            );
            let mut config = config.clone();
            let mut required = BTreeSet::new();
            if let Some(missing) = self.required.get(key) {
                required.extend(missing.iter().cloned());
            }
            for (key, value) in &mut config.env {
                if !value.is_empty() {
                    required.insert(key.clone());
                    value.clear();
                }
            }
            saved.push(Saved {
                name: key.name.clone(),
                module: key.module.clone(),
                main: key.main.clone(),
                config,
                required: required.into_iter().collect(),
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
) -> Result<[u8; 32]> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SERIAL
        .lock()
        .map_err(|_| anyhow::anyhow!("Spring Boot settings unavailable"))?;
    let path =
        directory_path(directory, root, roots, true)?.context("Cannot create dashboard storage")?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    ensure!(
        read(&path)?.map(|data| <[u8; 32]>::from(Sha256::digest(data))) == old,
        "Configurations changed. Refresh before saving"
    );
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
            tree: WorktreeId::from_usize(1),
            module: "orders".into(),
            main: "sample.App".into(),
            name: name.into(),
        }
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
        publish(&directory, &root, roots, None, &data)?;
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
        assert!(publish(&directory, &root, roots, None, &data).is_err());
        assert!(publish(&root.join("config"), &root, roots, None, &data).is_err());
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
