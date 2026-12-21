use anyhow::{Context as _, Result, bail, ensure};
use collections::BTreeMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};
use std::path::{Component, Path};

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
pub struct JdkSettingsContent {
    /// Explicitly registered local JDK homes.
    pub homes: Option<Vec<String>>,
    /// Suppress automatic discovery without removing anything from disk.
    pub hidden: Option<Vec<String>>,
    /// Default SDK for Java projects. Does not change tool launchers.
    pub default: Option<String>,
    /// Absolute local worktree directories mapped to their Java settings.
    pub projects: Option<BTreeMap<String, JdkProjectSettings>>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
pub struct JdkProjectSettings {
    pub sdk: Option<String>,
    pub language_level: Option<u32>,
    pub compiler: Option<String>,
    pub maven_importer: Option<String>,
    pub maven_runner: Option<String>,
    /// Java home for the Gradle launcher, independent of project and compiler SDKs.
    pub gradle: Option<String>,
    /// JDK to offer to Maven in a process-local toolchains file.
    pub maven_toolchain: Option<String>,
    pub jdtls: Option<String>,
    pub spring: Option<String>,
    /// Directories relative to this worktree. The deepest matching binding wins.
    pub modules: Option<BTreeMap<String, JdkModuleSettings>>,
    /// Exact unshortened Java task label mapped to the task's runtime JDK.
    pub runs: Option<BTreeMap<String, String>>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
pub struct JdkModuleSettings {
    pub sdk: Option<String>,
    pub language_level: Option<u32>,
    pub compiler: Option<String>,
}

fn absolute(path: &Path) -> Result<String> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "Expected an absolute local directory"
    );
    let text = path.to_str().context("Directory is not valid UTF-8")?;
    ensure!(!text.chars().any(char::is_control), "Invalid directory");
    Ok(text.to_owned())
}

fn module_key(root: &Path, module: &Path) -> Result<String> {
    let relative = module.strip_prefix(root).unwrap_or(module);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            && !relative.as_os_str().is_empty(),
        "Choose a module inside the project"
    );
    let parts = relative
        .iter()
        .map(|part| part.to_str().context("Invalid module path"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        parts
            .iter()
            .all(|part| !part.contains('\\') && !part.chars().any(char::is_control)),
        "Invalid module directory"
    );
    Ok(parts.join("/"))
}

impl JdkSettingsContent {
    pub fn register(&mut self, home: &Path) -> Result<()> {
        let path = absolute(home)?;
        if let Some(hidden) = &mut self.hidden {
            hidden.retain(|entry| Path::new(entry) != home)
        }
        let homes = self.homes.get_or_insert_default();
        if !homes.iter().any(|entry| Path::new(entry) == home) {
            homes.push(path);
        }
        Ok(())
    }

    pub fn uses(&self, home: &Path) -> Vec<String> {
        let mut uses = Vec::new();
        for (root, project) in self.projects.iter().flatten() {
            let assigned = [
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
            .any(|path| Path::new(path) == home);
            if assigned
                || project
                    .modules
                    .iter()
                    .flat_map(|items| items.values())
                    .any(|module| {
                        [&module.sdk, &module.compiler]
                            .into_iter()
                            .flatten()
                            .any(|path| Path::new(path) == home)
                    })
                || project
                    .runs
                    .iter()
                    .flat_map(|items| items.values())
                    .any(|path| Path::new(path) == home)
            {
                uses.push(root.clone());
            }
        }
        uses
    }

    pub fn remove(&mut self, home: &Path) -> Result<()> {
        let path = absolute(home)?;
        ensure!(
            self.default.as_deref().map(Path::new) != Some(home) && self.uses(home).is_empty(),
            "Reassign the JDK before removing it"
        );
        if let Some(homes) = &mut self.homes {
            homes.retain(|entry| Path::new(entry) != home);
        }
        let hidden = self.hidden.get_or_insert_default();
        if !hidden.contains(&path) {
            hidden.push(path);
        }
        Ok(())
    }

    pub fn set_default(&mut self, home: Option<&Path>) -> Result<()> {
        self.default = home.map(absolute).transpose()?;
        Ok(())
    }

    pub fn assign(
        &mut self,
        root: &Path,
        module: Option<&Path>,
        role: &str,
        run: Option<&str>,
        home: Option<&Path>,
    ) -> Result<()> {
        let root_key = absolute(root)?;
        let value = home.map(absolute).transpose()?;
        let module = module.map(|path| module_key(root, path)).transpose()?;
        let mut project = self
            .projects
            .as_ref()
            .and_then(|entries| entries.get(&root_key))
            .cloned()
            .unwrap_or_default();
        match role {
            "sdk" | "project" => project.sdk = value,
            "module" | "compiler" if module.is_some() => {
                let key = module.context("Module required")?;
                let items = project.modules.get_or_insert_default();
                let binding = items.entry(key.clone()).or_default();
                if role == "compiler" {
                    binding.compiler = value;
                } else {
                    binding.sdk = value;
                }
                if *binding == JdkModuleSettings::default() {
                    items.remove(&key);
                }
            }
            "compiler" => project.compiler = value,
            "maven_importer" => project.maven_importer = value,
            "maven_runner" => project.maven_runner = value,
            "gradle" => project.gradle = value,
            "maven_toolchain" => project.maven_toolchain = value,
            "jdtls" => project.jdtls = value,
            "spring" => project.spring = value,
            "run" => {
                let label = run
                    .map(str::trim)
                    .filter(|label| !label.is_empty() && !label.chars().any(char::is_control))
                    .context("Enter a Java task name")?;
                let items = project.runs.get_or_insert_default();
                if let Some(value) = value {
                    items.insert(label.to_owned(), value);
                } else {
                    items.remove(label);
                }
            }
            _ => bail!("Unsupported JDK role or missing module"),
        }
        self.store_project(root_key, project);
        Ok(())
    }

    pub fn set_level(
        &mut self,
        root: &Path,
        module: Option<&Path>,
        level: Option<u32>,
    ) -> Result<()> {
        ensure!(
            level.is_none_or(|level| (8..=99).contains(&level)),
            "Unsupported Java language level"
        );
        let root_key = absolute(root)?;
        let mut project = self
            .projects
            .as_ref()
            .and_then(|entries| entries.get(&root_key))
            .cloned()
            .unwrap_or_default();
        if let Some(module) = module {
            let key = module_key(root, module)?;
            let modules = project.modules.get_or_insert_default();
            let entry = modules.entry(key.clone()).or_default();
            entry.language_level = level;
            if *entry == JdkModuleSettings::default() {
                modules.remove(&key);
            }
        } else {
            project.language_level = level;
        }
        self.store_project(root_key, project);
        Ok(())
    }

    fn store_project(&mut self, root: String, mut project: JdkProjectSettings) {
        if project.modules.as_ref().is_some_and(BTreeMap::is_empty) {
            project.modules = None;
        }
        if project.runs.as_ref().is_some_and(BTreeMap::is_empty) {
            project.runs = None;
        }
        let entries = self.projects.get_or_insert_default();
        if project == JdkProjectSettings::default() {
            entries.remove(&root);
        } else {
            entries.insert(root, project);
        }
        if entries.is_empty() {
            self.projects = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jdk_registration_rejects_escape_and_live_removal() -> Result<()> {
        let root = std::env::temp_dir().join("project");
        let home = std::env::temp_dir().join("java 17");
        let mut config = JdkSettingsContent::default();
        config.register(&home)?;
        config.register(&home)?;
        assert_eq!(config.homes.as_ref().map(Vec::len), Some(1));
        assert!(
            config
                .assign(
                    &root,
                    Some(Path::new("../outside")),
                    "module",
                    None,
                    Some(&home)
                )
                .is_err()
        );
        assert!(config.projects.is_none());
        config.assign(
            &root,
            Some(&root.join("lib/sub")),
            "module",
            None,
            Some(&home),
        )?;
        assert!(config.remove(&home).is_err());
        config.assign(&root, Some(Path::new("lib/sub")), "module", None, None)?;
        assert!(config.projects.is_none());
        config.set_default(Some(&home))?;
        assert!(config.remove(&home).is_err());
        config.set_default(None)?;
        config.remove(&home)?;
        assert!(config.hidden.as_ref().is_some_and(|items| items.len() == 1));
        config.register(&home)?;
        assert!(config.hidden.as_ref().is_some_and(Vec::is_empty));
        Ok(())
    }
}
