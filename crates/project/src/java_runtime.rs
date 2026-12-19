use crate::project_settings::ProjectSettings;
use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::App;
use lsp::LanguageServerName;
use serde_json::{Value, json};
use settings::Settings as _;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};
use util::paths::SanitizedPath;

pub(crate) const JDTLS: LanguageServerName = LanguageServerName::new_static("jdtls");

#[derive(Default)]
pub struct JavaHomes {
    launcher: Option<PathBuf>,
    runtimes: Vec<(u32, PathBuf)>,
}

#[derive(Default)]
pub(crate) struct Installations(BTreeMap<u32, PathBuf>);

fn major(version: &str) -> Option<u32> {
    version
        .strip_prefix("1.")
        .unwrap_or(version)
        .split(['.', '-', '+'])
        .next()?
        .parse()
        .ok()
}

fn configured_home(value: &Value) -> Option<PathBuf> {
    let path = Path::new(value.as_str()?);
    Some(match path.strip_prefix("~") {
        Ok(relative) => paths::home_dir().join(relative),
        Err(_) => path.to_path_buf(),
    })
}

impl JavaHomes {
    pub fn for_user(cx: &App) -> Self {
        let Some(settings) = ProjectSettings::get_global(cx).lsp.get(&JDTLS) else {
            return Self::default();
        };
        let mut homes = Self::default();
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

    fn add_runtimes(&mut self, values: Option<&Value>) {
        if let Some(runtimes) = values.and_then(Value::as_array) {
            self.runtimes.extend(runtimes.iter().filter_map(|runtime| {
                let version = major(runtime.get("name")?.as_str()?.strip_prefix("JavaSE-")?)?;
                Some((version, configured_home(runtime.get("path")?)?))
            }));
        }
    }

    pub(crate) fn discover(self, root: &Path) -> Installations {
        let mut installations = Installations::default();
        let Ok(root) = root.canonicalize() else {
            return installations;
        };
        if let Some(path) = self.launcher {
            installations.register(&path, &root, Some(25));
        }
        if let Ok(exe) = env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let directory = if cfg!(target_os = "macos") && dir.ends_with("Contents/MacOS") {
                dir.join("../Resources")
            } else {
                dir.to_path_buf()
            };
            installations.register(&directory.join("jdtls-jdk"), &root, Some(25));
        }
        for (version, path) in self.runtimes {
            if version != 25 {
                installations.register(&path, &root, Some(version));
            }
        }
        for key in ["JAVA_HOME", "JDK_HOME"] {
            if let Some(home) = env::var_os(key) {
                installations.register(Path::new(&home), &root, None);
            }
        }
        for version in 8..=25 {
            for key in [
                format!("JAVA_{version}_HOME"),
                format!("JAVA{version}_HOME"),
                format!("JDK{version}_HOME"),
            ] {
                if let Some(home) = env::var_os(key) {
                    installations.register(Path::new(&home), &root, Some(version));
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
                    installations.register(
                        &Path::new(prefix)
                            .join(name)
                            .join("libexec/openjdk.jdk/Contents/Home"),
                        &root,
                        None,
                    );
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
                ] {
                    directories.push(Path::new(&program_files).join(vendor));
                }
            }
        } else {
            directories.push(PathBuf::from("/usr/lib/jvm"));
        }
        for dir in directories {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut homes: Vec<_> = entries
                .take(128)
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect();
            homes.sort();
            for home in homes.into_iter().rev() {
                installations.register(&home, &root, None);
                if cfg!(target_os = "macos") {
                    installations.register(&home.join("Contents/Home"), &root, None);
                }
            }
        }
        installations
    }

    pub fn analysis_properties(self, root: &Path) -> BTreeMap<String, String> {
        let homes = self.discover(root);
        let mut properties = BTreeMap::new();
        for (version, home) in homes.0 {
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
    fn register(&mut self, home: &Path, root: &Path, expected: Option<u32>) {
        if !home.is_absolute() {
            return;
        }
        let Ok(home) = home.canonicalize() else {
            return;
        };
        if home.starts_with(root) {
            return;
        }
        // Some macOS distributions expose a shim directory with a symlink to Contents/Home.
        let Ok(release) = home.join("release").canonicalize() else {
            return;
        };
        if !release.starts_with(&home) || release.starts_with(root) || !release.ends_with("release")
        {
            return;
        }
        let Some(home) = release.parent() else { return };
        if !release
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() < 64 * 1024)
        {
            return;
        }
        let Ok(contents) = fs::read_to_string(&release) else {
            return;
        };
        let Some(version) = contents
            .lines()
            .find_map(|line| major(line.strip_prefix("JAVA_VERSION=")?.trim_matches('"')))
        else {
            return;
        };
        if expected.is_some_and(|wanted| wanted != version) || !(8..=25).contains(&version) {
            return;
        }
        let platform = if version == 8 {
            "jre/lib/rt.jar"
        } else {
            "lib/modules"
        };
        for name in ["bin/java", "bin/javac", platform] {
            let executable = name != platform;
            let suffix = if executable {
                env::consts::EXE_SUFFIX
            } else {
                ""
            };
            let path = home.join(format!("{name}{suffix}"));
            let Ok(metadata) = fs::metadata(&path) else {
                return;
            };
            if !metadata.is_file()
                || metadata.len() == 0
                || !path.canonicalize().is_ok_and(|file| file.starts_with(home))
            {
                return;
            }
            #[cfg(unix)]
            if executable {
                use std::os::unix::fs::PermissionsExt as _;
                if metadata.permissions().mode() & 0o111 == 0 {
                    return;
                }
            }
        }
        self.0
            .entry(version)
            .or_insert_with(|| SanitizedPath::new(home).as_path().to_path_buf());
    }

    pub(crate) fn launcher(&self) -> Result<&Path> {
        self.0.get(&25).map(PathBuf::as_path).context(
            "JDT LS requires a full JDK 25. Repair the Luma installation or set \
             lsp.jdtls.settings.java_home to a JDK 25 in user settings.",
        )
    }

    pub(crate) fn configure_binary(&self, binary: &mut lsp::LanguageServerBinary) -> Result<()> {
        let home = self.launcher()?;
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
        let runtimes: Vec<_> = self
            .0
            .range(..25)
            .filter_map(|(&version, home)| {
                let name = if version == 8 {
                    "JavaSE-1.8".into()
                } else {
                    format!("JavaSE-{version}")
                };
                let path = home.to_str()?;
                Some(json!({"name":name, "path":path}))
            })
            .collect();
        copy_runtimes(settings, &Value::Array(runtimes));
    }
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

pub(crate) fn configure_environment(
    environment: &mut HashMap<String, String>,
    home: &Path,
) -> Result<()> {
    let home_string = home.to_str().context("Invalid JDT LS JDK path")?;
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
    fn java_runtime_rejects_incomplete_candidates_before_bundle() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let partial = jdk(&temp.path().join("partial"), "25")?;
        fs::remove_file(partial.join("lib/modules"))?;
        let mut installations = Installations::default();
        installations.register(&partial, &root, Some(25));
        assert!(installations.launcher().is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let damaged = jdk(&temp.path().join("damaged"), "25")?;
            fs::set_permissions(damaged.join("bin/java"), fs::Permissions::from_mode(0o644))?;
            installations.register(&damaged, &root, Some(25));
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
    fn java_runtime_launcher_is_independent_and_rejects_worktree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let old = jdk(&temp.path().join("java8"), "1.8.0_514")?;
        let fake = jdk(&root.join("jdk"), "25.0.5")?;
        let root = root.canonicalize()?;
        let bundle = jdk(&temp.path().join("bundle"), "25.0.5")?;
        let mut installations = Installations::default();
        installations.register(&old, &root, None);
        installations.register(&fake, &root, None);
        assert!(installations.launcher().is_err());
        installations.register(&bundle, &root, Some(25));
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
        installations.register(&jdk17, &root, Some(25));
        assert!(installations.launcher().is_err());
        installations.register(&jdk17, &root, None);
        let mut settings =
            json!({"java":{"configuration":{"runtimes":[{"name":"JavaSE-17","path":"explicit"}]}}});
        let original = settings.clone();
        installations.merge_runtimes(&mut settings);
        assert_eq!(settings, original);
        Ok(())
    }
}
