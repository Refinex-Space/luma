use super::*;
use sha2::{Digest as _, Sha256};
use std::collections::VecDeque;

const MAX_MODULES: usize = 4096;
const MAX_TEST_TASKS: usize = 16384;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IncludedBuild {
    pub path: String,
    pub alias: String,
    #[serde(skip)]
    pub parent: String,
    pub directory: PathBuf,
    #[serde(skip)]
    pub settings_file: Option<PathBuf>,
}

pub(super) fn root_path() -> String {
    ":".into()
}

pub(super) fn invalid() -> &'static str {
    i18n::t("Invalid Gradle report. Check project paths and refresh.")
}

pub(super) fn prepare_inputs(
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &App,
) -> Task<Result<bool>> {
    // Settings may name siblings at any depth. Expand deferred worktree
    // metadata only on explicit import, without changing the project tree UI.
    crate::symbol_index::prepare_sources_for_tree(
        project,
        Some(tree),
        |_, _, path| {
            !path
                .components()
                .any(|part| matches!(part, ".gradle" | ".git" | ".m2" | "node_modules" | "target"))
        },
        cx,
    )
}

pub(super) fn participants(scope: &Scope, root: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut available = BTreeSet::new();
    // Only advertise directories with visible Gradle descriptors. The build
    // itself provides the authoritative include graph and configured aliases.
    for file in scope.files.files(false, 0) {
        let relative = file.path.as_std_path();
        let Some(name) = relative.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !runner::SETTINGS.contains(&name) && !runner::BUILD.contains(&name) {
            continue;
        }
        let path = scope.worktree.join(relative);
        let Some(parent) = path.parent() else {
            continue;
        };
        if parent == root
            || available.contains(parent)
            || !scope.access.allows(&path)
            || parent.ends_with("buildSrc")
            || !runner::canonical(parent)
        {
            continue;
        }
        if runner::check_file(&path).is_ok() {
            available.insert(parent.to_owned());
            ensure!(available.len() <= MAX_MODULES, "{}", invalid());
        }
    }
    Ok(available)
}

impl IncludedBuild {
    fn bind(&mut self, parent: &str) -> Result<()> {
        ensure!(
            absolute(&self.directory)
                && segment(&self.alias)
                && identifier(&self.path)
                && self
                    .path
                    .strip_prefix(':')
                    .is_some_and(|path| path.split(':').all(segment))
                && self.path != parent,
            "{}",
            invalid()
        );
        self.parent = parent.to_owned();
        Ok(())
    }
}

impl Report {
    fn decode(bytes: &[u8], expected: &str) -> Result<Self> {
        ensure!(bytes.len() <= runner::REPORT_LIMIT, "{}", invalid());
        let mut part: Self = serde_json::from_slice(bytes).ok().context(invalid())?;
        ensure!(
            part.schema == 1
                && part.build_path == expected
                && (1..=MAX_MODULES).contains(&part.modules.len())
                && part.included_builds.len() < MAX_MODULES
                && part.test_tasks.len() <= MAX_TEST_TASKS
                && part.jvm_version > 0
                && absolute(&part.jvm_home)
                && identifier(&part.gradle_version)
                && part.modules.iter().any(|module| module.path == expected),
            "{}",
            invalid()
        );
        for module in &mut part.modules {
            module.build_path.clone_from(&part.build_path);
        }
        for build in &mut part.included_builds {
            build.bind(expected)?;
        }
        Ok(part)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn parse(data: &[u8], root: &Path) -> Result<Self> {
        let report = Self::decode(data, ":")?;
        ensure!(report.included_builds.is_empty(), "{}", invalid());
        report.validate(root)
    }

    pub(super) fn load(
        root: &Path,
        data: &[u8],
        directory: &Path,
        allowed: &BTreeSet<PathBuf>,
    ) -> Result<Self> {
        ensure!(absolute(root), "{}", invalid());
        let mut combined = Self::decode(data, ":")?;
        let mut budget = runner::REPORT_LIMIT
            .checked_sub(data.len())
            .context(invalid())?;
        let mut read = |file: PathBuf| -> Result<Vec<u8>> {
            let bytes = runner::report_bytes(&file)?;
            budget = budget.checked_sub(bytes.len()).context(invalid())?;
            Ok(bytes)
        };
        let tasks = |report: &mut Self, bytes: Vec<u8>| -> Result<()> {
            ensure!(report.test_tasks.is_empty(), "{}", invalid());
            report.test_tasks = serde_json::from_slice(&bytes).ok().context(invalid())?;
            ensure!(report.test_tasks.len() <= MAX_TEST_TASKS, "{}", invalid());
            let owners = report
                .modules
                .iter()
                .map(|module| module.path.as_str())
                .collect::<BTreeSet<_>>();
            ensure!(
                report
                    .test_tasks
                    .iter()
                    .all(|task| task.module().is_some_and(|owner| owners.contains(owner))),
                "{}",
                invalid()
            );
            Ok(())
        };
        tasks(&mut combined, read(directory.join("test-tasks.json"))?)?;
        let mut pending = VecDeque::from(std::mem::take(&mut combined.included_builds));
        let mut seen = BTreeSet::from([root.to_owned()]);
        let mut identities = BTreeSet::from([root_path()]);
        while let Some(member) = pending.pop_front() {
            ensure!(
                allowed.contains(&member.directory)
                    && seen.insert(member.directory.clone())
                    && identities.insert(member.path.clone()),
                "{}",
                invalid()
            );
            let key = format!("{:x}", Sha256::digest(member.path.as_bytes()));
            let mut part = Self::decode(
                &read(directory.join(format!("member-{key}.json")))?,
                &member.path,
            )?;
            tasks(
                &mut part,
                read(directory.join(format!("tests-{key}.json")))?,
            )?;
            ensure!(
                part.gradle_version == combined.gradle_version
                    && part.jvm_home == combined.jvm_home
                    && part.jvm_version == combined.jvm_version
                    && part.modules.len() + combined.modules.len() <= MAX_MODULES
                    && pending.len() + seen.len() + part.included_builds.len() <= MAX_MODULES
                    && part.test_tasks.len() + combined.test_tasks.len() <= MAX_TEST_TASKS,
                "{}",
                invalid()
            );
            pending.extend(part.included_builds);
            combined.included_builds.push(member);
            combined.incomplete |= part.incomplete;
            combined.modules.extend(part.modules);
            combined.test_tasks.extend(part.test_tasks);
        }
        combined
            .included_builds
            .sort_by(|left, right| left.path.cmp(&right.path));
        combined.validate(root)
    }
}

impl Module {
    pub fn display_name(&self) -> &str {
        if self.build_path == ":" {
            &self.name
        } else {
            &self.path
        }
    }
}

impl GradleProject {
    pub fn build_settings(&self, module: &Module) -> Option<&Path> {
        if module.build_path == ":" {
            self.settings_file.as_deref()
        } else {
            self.included_builds
                .iter()
                .find(|build| build.path == module.build_path)?
                .settings_file
                .as_deref()
        }
    }

    pub fn build_directory(&self, module: &Module) -> Option<&Path> {
        if module.build_path == ":" {
            Some(&self.root)
        } else {
            self.included_builds
                .iter()
                .find(|build| build.path == module.build_path)
                .map(|build| build.directory.as_path())
        }
    }

    pub(super) fn owns(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
            || self
                .included_builds
                .iter()
                .any(|build| path.starts_with(&build.directory))
    }
}

pub(super) fn bind_task(
    command: &mut std::process::Command,
    directory: &Path,
    model: &GradleProject,
    task: &str,
    tests: Option<&str>,
) -> Result<()> {
    use serde_json::json;
    use std::fs;

    let module = task_owner(task)
        .and_then(|path| model.module(path))
        .context(stale())?;
    ensure!(model.has_task(task), "{}", stale());
    let mut chain = vec![json!({"path":":", "directory":model.root})];
    let mut local = module.path.as_str();
    if module.build_path != ":" {
        // A shared participant can be included by B but have the absolute
        // build path :D. Gradle's task path is not a parent pointer.
        let mut current = module.build_path.as_str();
        let mut lineage = Vec::new();
        while current != ":" {
            ensure!(lineage.len() < model.included_builds.len(), "{}", stale());
            let index = model
                .included_builds
                .binary_search_by(|member| member.path.as_str().cmp(current))
                .ok()
                .context(stale())?;
            let member = model.included_builds.get(index).context(stale())?;
            lineage.push(
                json!({"path":member.path,"directory":member.directory,"alias":member.alias}),
            );
            current = &member.parent;
        }
        chain.extend(lineage.into_iter().rev());
        local = module
            .path
            .strip_prefix(module.build_path.as_str())
            .context(stale())?;
        if local.is_empty() {
            local = ":";
        }
    }
    let name = task.rsplit_once(':').context(stale())?.1;
    let mut arguments = vec![task];
    if let Some(selector) = tests {
        arguments.extend(["--tests", selector]);
    }
    let file = directory.join("task.json");
    serde_json::to_writer(
        fs::File::create_new(&file)?,
        &json!({
            "chain":chain, "directory":module.directory, "module":local,
            "name":name, "arguments":arguments,
        }),
    )?;
    let script = directory.join("selection.gradle");
    use std::io::Write as _;
    fs::File::create_new(&script)?.write_all(include_bytes!("selection.gradle"))?;
    let mut property = std::ffi::OsString::from("-PlumaTaskSelection=");
    property.push(file);
    command.arg("-I").arg(script).arg(property);
    Ok(())
}
