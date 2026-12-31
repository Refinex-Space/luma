use super::process::execute;
use super::*;
use async_channel::Receiver;
use gpui::BackgroundExecutor;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read as _, Write as _},
    process::Command,
};
use util::paths::SanitizedPath;

pub(super) const REPORT_LIMIT: usize = 16 * 1024 * 1024;
const SCRIPT: &str = include_str!("../../../../script/gradle-project-model.gradle");
pub(super) const SETTINGS: [&str; 2] = ["settings.gradle", "settings.gradle.kts"];
pub(super) const BUILD: [&str; 2] = ["build.gradle", "build.gradle.kts"];
const WRAPPER: &str = if cfg!(windows) {
    "gradlew.bat"
} else {
    "gradlew"
};

pub(super) fn canonical(path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|real| SanitizedPath::new(&real).as_path() == path)
}

pub(super) fn check_file(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata().is_ok_and(|m| m.is_file()) && canonical(path),
        "{}",
        i18n::t("Gradle needs regular, unlinked build files.")
    );
    Ok(())
}

fn present(path: &Path, access: &Access) -> Result<bool> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => {
            ensure!(access.allows(path), "{}", stale());
            check_file(path)?;
            Ok(true)
        }
    }
}

fn descriptor(directory: &Path, names: [&str; 2], access: &Access) -> Result<Option<PathBuf>> {
    let mut descriptor = None;
    for name in names {
        let file = directory.join(name);
        if present(&file, access)? {
            ensure!(
                descriptor.is_none(),
                "{}",
                i18n::t(
                    "Multiple Gradle scripts describe the same project. Keep one settings and one build script."
                )
            );
            descriptor = Some(file);
        }
    }
    Ok(descriptor)
}

pub(super) fn discover(anchor: &Path, scope: &Scope) -> Result<PathBuf> {
    let missing = i18n::t("Open a file inside a Gradle build or open its root directory.");
    ensure!(canonical(anchor), "{missing}");
    let mut standalone = None;
    let directory = if anchor.is_dir() {
        anchor
    } else {
        anchor.parent().context(missing)?
    };
    for dir in directory
        .ancestors()
        .take_while(|dir| dir.starts_with(&scope.worktree))
    {
        if descriptor(dir, SETTINGS, &scope.access)?.is_some() {
            return Ok(dir.to_path_buf());
        }
        if standalone.is_none() && descriptor(dir, BUILD, &scope.access)?.is_some() {
            standalone = Some(dir.to_path_buf());
        }
    }
    let root = standalone.context(missing)?;
    // Without a settings file Gradle itself may walk past the trusted worktree.
    for parent in scope.worktree.ancestors().skip(1) {
        for name in SETTINGS {
            ensure!(
                parent
                    .join(name)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "{}",
                i18n::t("Open the Gradle settings directory as a trusted worktree.")
            );
        }
    }
    Ok(root)
}

#[derive(Clone, Debug)]
pub(super) struct Origin {
    pub(super) worktree: PathBuf,
    pub(super) trust: Option<WorktreeTrustVersion>,
    pub(super) selection: Selection,
    launcher_jdk: Option<PathBuf>,
    inputs: InputHashes,
    executable_digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InputVersion {
    modified: (u64, u32),
    size: u64,
    #[cfg(unix)]
    inode: u64,
}

impl InputVersion {
    fn metadata(metadata: &fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        let time = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(Self {
            modified: (time.as_secs(), time.subsec_nanos()),
            size: metadata.len(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }

    pub(super) fn entry(entry: &worktree::Entry) -> Option<Self> {
        Some(Self {
            modified: entry.mtime?.to_seconds_and_nanos_for_persistence()?,
            size: entry.size,
            #[cfg(unix)]
            inode: entry.inode,
        })
    }

    #[cfg(test)]
    pub(super) fn read(path: &Path) -> Option<Self> {
        Self::metadata(&path.symlink_metadata().ok()?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileInput {
    digest: [u8; 32],
    version: Option<InputVersion>,
}

fn hash(file: &Path, remaining: &mut u64) -> Result<FileInput> {
    check_file(file)?;
    let mut input = fs::File::open(file).ok().context(stale())?;
    let metadata = input.metadata().ok().context(stale())?;
    ensure!(
        metadata.is_file() && metadata.len() <= *remaining,
        "{}",
        i18n::t("Gradle build files exceed the import limit.")
    );
    let mut digest = Sha256::new();
    let count = std::io::copy(&mut (&mut input).take(metadata.len() + 1), &mut digest)
        .ok()
        .context(stale())?;
    ensure!(count == metadata.len() && canonical(file), "{}", stale());
    *remaining -= count;
    Ok(FileInput {
        digest: digest.finalize().into(),
        version: InputVersion::metadata(&metadata),
    })
}

pub(super) fn snapshot<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
    scope: &Scope,
) -> Result<InputHashes> {
    let mut remaining = 64 * 1024 * 1024;
    let mut inputs = BTreeMap::new();
    for path in paths {
        let value = if present(path, &scope.access)? {
            Some(hash(path, &mut remaining)?)
        } else {
            None
        };
        inputs.insert(path.clone(), value);
    }
    Ok(inputs)
}

fn wrapper_files(root: &Path) -> [PathBuf; 4] {
    [
        root.join(WRAPPER),
        root.join("gradle/wrapper/gradle-wrapper.jar"),
        root.join("gradle/wrapper/gradle-wrapper.properties"),
        root.join(if cfg!(windows) {
            "gradlew"
        } else {
            "gradlew.bat"
        }),
    ]
}

pub(super) fn environment(
    scope: &Scope,
    root: &Path,
    selection: &Selection,
) -> Result<GradleEnvironment> {
    let [script, jar, properties, other_script] = wrapper_files(root);
    let script_present = present(&script, &scope.access)?;
    let jar_present = present(&jar, &scope.access)?;
    let properties_present = present(&properties, &scope.access)?;
    let (source, executable) = if script_present
        && jar_present
        && properties_present
        && environment::executable(&script)
        && [&jar, &properties]
            .iter()
            .all(|path| path.metadata().is_ok_and(|info| info.len() > 0))
    {
        (GradleSource::Wrapper, Some(script))
    } else if script_present
        || jar_present
        || properties_present
        || present(&other_script, &scope.access)?
    {
        (GradleSource::IncompleteWrapper, None)
    } else {
        environment::installation(
            selection.installation.as_deref(),
            std::env::var_os("GRADLE_HOME").as_deref(),
            std::env::var_os("PATH").as_deref(),
            &scope.roots,
        )
    };
    Ok(GradleEnvironment {
        tree: scope.tree,
        root: root.to_path_buf(),
        configured: selection.installation.clone(),
        source,
        executable,
        launcher_jdk: environment::launcher_jdk(selection, &scope.roots)?,
    })
}

#[derive(Clone, Debug)]
pub struct GradleImport {
    pub(super) tree: WorktreeId,
    anchor: PathBuf,
    pub root: PathBuf,
    settings: Option<PathBuf>,
    pub wrapper: bool,
    pub executable: PathBuf,
    pub(super) origin: Origin,
}

impl GradleImport {
    pub(super) fn identify(
        scope: &Scope,
        anchor: &Path,
        root: &Path,
        selection: &Selection,
    ) -> Result<Self> {
        ensure!(discover(root, scope)? == root, "{}", stale());
        let settings = descriptor(root, SETTINGS, &scope.access)?;
        let preview = environment(scope, root, selection)?;
        let executable = preview.executable.context(match preview.source {
            GradleSource::IncompleteWrapper => i18n::t(
                "Incomplete Gradle Wrapper. Restore the script, JAR and properties together.",
            ),
            _ => i18n::t("Configure a local Gradle installation, add a Wrapper or check PATH."),
        })?;
        let inputs = snapshot(
            wrapper_files(root).iter().chain(
                SETTINGS
                    .into_iter()
                    .chain(BUILD)
                    .chain([
                        "gradle.properties",
                        "gradle/gradle-daemon-jvm.properties",
                        "gradle/libs.versions.toml",
                        "gradle/verification-metadata.xml",
                        "gradle.lockfile",
                    ])
                    .map(|name| root.join(name))
                    .collect::<Vec<_>>()
                    .iter(),
            ),
            scope,
        )?;
        let executable_digest = hash(&executable, &mut (2 * 1024 * 1024))?.digest;
        Ok(Self {
            anchor: anchor.to_path_buf(),
            tree: scope.tree,
            root: root.to_path_buf(),
            settings,
            wrapper: preview.source == GradleSource::Wrapper,
            executable,
            origin: Origin {
                worktree: scope.worktree.clone(),
                trust: Some(scope.trust),
                launcher_jdk: preview.launcher_jdk,
                selection: selection.clone(),
                inputs,
                executable_digest,
            },
        })
    }

    fn finish(
        mut self,
        tree: WorktreeId,
        mut report: Report,
        scope: Option<&Scope>,
    ) -> Result<GradleProject> {
        let mut catalog_files = Vec::new();
        if let Some(scope) = scope {
            self.recheck(scope)?;
            let mut additional = BTreeSet::new();
            for member in &mut report.included_builds {
                ensure!(
                    scope.access.allows(&member.directory) && canonical(&member.directory),
                    "{}",
                    stale()
                );
                member.settings_file = descriptor(&member.directory, SETTINGS, &scope.access)?;
                additional.extend(
                    SETTINGS
                        .into_iter()
                        .chain([
                            "gradle/libs.versions.toml",
                            "gradle/verification-metadata.xml",
                        ])
                        .map(|name| member.directory.join(name)),
                );
                additional.extend(wrapper_files(&member.directory));
            }
            for module in &report.modules {
                ensure!(
                    (module.directory == scope.worktree || scope.access.allows(&module.directory))
                        && (!module.directory.exists() || canonical(&module.directory)),
                    "{}",
                    stale()
                );
                let names = BUILD
                    .into_iter()
                    .chain(["gradle.properties", "gradle.lockfile"]);
                additional.extend(names.map(|name| module.directory.join(name)));
                if let Some(file) = &module.build_file {
                    // A report must never turn an arbitrary local file into an editor action.
                    ensure!(
                        file.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(
                                |name| name.ends_with(".gradle") || name.ends_with(".gradle.kts")
                            ),
                        "{}",
                        stale()
                    );
                    ensure!(present(file, &scope.access)?, "{}", stale());
                    additional.insert(file.clone());
                }
            }
            additional.retain(|path| !self.origin.inputs.contains_key(path));
            self.origin
                .inputs
                .extend(snapshot(additional.iter(), scope)?);
            for directory in std::iter::once(&self.root)
                .chain(report.included_builds.iter().map(|build| &build.directory))
            {
                let catalog = directory.join("gradle/libs.versions.toml");
                if self
                    .origin
                    .inputs
                    .get(&catalog)
                    .is_some_and(Option::is_some)
                {
                    catalog_files.push(catalog);
                }
            }
        }
        let model = GradleProject {
            root: self.root,
            tree,
            settings_file: self.settings,
            included_builds: report.included_builds,
            catalog_files,
            wrapper: self.wrapper,
            executable: self.executable,
            gradle_version: report.gradle_version,
            launcher_jdk: self.origin.launcher_jdk.clone(),
            project_sdk: self.origin.selection.sdk.clone(),
            jvm_home: report.jvm_home,
            jvm_version: report.jvm_version,
            incomplete: report.incomplete,
            modules: report.modules,
            test_tasks: report.test_tasks,
            origin: self.origin,
        };
        model.check_test_tasks()?;
        Ok(model)
    }

    pub(super) fn recheck(&self, scope: &Scope) -> Result<()> {
        ensure!(discover(&self.anchor, scope)? == self.root, "{}", stale());
        self.origin.recheck(scope, &self.root, &self.executable)
    }
}

impl Origin {
    pub(super) fn proof(&self, store: &build_snapshot::Store) -> Result<build_snapshot::Proof> {
        // Retain the checksums verified by Gradle import, including missing controls.
        // Reading them for the first time here would accept a post-import edit.
        store.recorded_inputs(
            self.inputs
                .iter()
                .map(|(path, input)| (path, input.as_ref().map(|file| file.digest)))
                .collect(),
        )
    }

    pub(super) fn matches(&self, file: &Path, version: InputVersion) -> bool {
        self.inputs
            .get(file)
            .and_then(Option::as_ref)
            .and_then(|input| input.version)
            == Some(version)
    }
    pub(super) fn recheck(&self, scope: &Scope, root: &Path, executable: &Path) -> Result<()> {
        ensure!(
            scope.worktree == self.worktree
                && self.trust == Some(scope.trust)
                && discover(root, scope)? == root,
            "{}",
            stale()
        );
        let preview = environment(scope, root, &self.selection)?;
        ensure!(
            preview.executable.as_deref() == Some(executable)
                && preview.launcher_jdk == self.launcher_jdk
                && hash(executable, &mut (2 * 1024 * 1024))?.digest == self.executable_digest
                && snapshot(self.inputs.keys(), scope)? == self.inputs,
            "{}",
            stale()
        );
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn sample(
    tree: WorktreeId,
    root: PathBuf,
    selection: Selection,
    report: &[u8],
) -> Result<GradleProject> {
    let report = Report::parse(report, &root)?;
    sample_model(tree, root, selection, report)
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn sample_model(
    tree: WorktreeId,
    root: PathBuf,
    selection: Selection,
    report: Report,
) -> Result<GradleProject> {
    let mut model = GradleImport {
        tree,
        anchor: root.clone(),
        root: root.clone(),
        settings: Some(root.join("settings.gradle")),
        wrapper: true,
        executable: root.join(WRAPPER),
        origin: Origin {
            worktree: root,
            trust: None,
            launcher_jdk: selection.launcher.clone(),
            selection,
            inputs: BTreeMap::new(),
            executable_digest: [0; 32],
        },
    }
    .finish(tree, report, None)?;
    let settings = model.root.join("settings.gradle.kts");
    if settings.is_file() {
        model.settings_file = Some(settings);
    }
    let catalog = model.root.join("gradle/libs.versions.toml");
    if catalog.is_file() {
        model.catalog_files.push(catalog);
    }
    for build in &mut model.included_builds {
        build.settings_file = SETTINGS
            .into_iter()
            .map(|name| build.directory.join(name))
            .find(|file| check_file(file).is_ok());
        let catalog = build.directory.join("gradle/libs.versions.toml");
        if check_file(&catalog).is_ok() {
            model.catalog_files.push(catalog);
        }
    }
    Ok(model)
}

pub(super) fn private_directory() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("luma-gradle-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

pub(super) fn command(
    scope: &Scope,
    root: &Path,
    executable: &Path,
    selection: &Selection,
) -> Result<Command> {
    let mut command = Command::new(executable);
    command.current_dir(root).args([
        "--offline",
        "--no-daemon",
        "--no-configuration-cache",
        "--no-build-cache",
        "--no-watch-fs",
        "--console=plain",
        "-Porg.gradle.java.installations.auto-download=false",
        "-q",
    ]);
    if let Some(home) = environment::launcher_jdk(selection, &scope.roots)? {
        let mut argument = std::ffi::OsString::from("-Dorg.gradle.java.home=");
        argument.push(&home);
        command.env("JAVA_HOME", home).arg(argument);
    }
    Ok(command)
}

pub(super) fn test_script(command: &mut Command, directory: &Path) -> Result<()> {
    let script = directory.join("testing.gradle");
    fs::File::create_new(&script)?.write_all(include_bytes!("testing.gradle"))?;
    let mut property = std::ffi::OsString::from("-PlumaTestDirectory=");
    property.push(directory);
    command.arg("-I").arg(script).arg(property);
    Ok(())
}

pub(super) enum Export<'a> {
    Project(&'a BTreeSet<PathBuf>),
    Processors,
}

pub(super) async fn export(
    scope: &Scope,
    build: &GradleImport,
    kind: Export<'_>,
    cancelled: Receiver<()>,
    executor: BackgroundExecutor,
) -> Result<(Vec<u8>, tempfile::TempDir)> {
    let (source, property, task, participants) = match kind {
        Export::Project(allowed) => (
            SCRIPT,
            "-PlumaGradleReport=",
            ":lumaGradleModel",
            Some(allowed),
        ),
        Export::Processors => (
            include_str!("../../../../script/java-source-sets.gradle"),
            "-PlumaProcessingReport=",
            ":lumaJavaSourceSets",
            None,
        ),
    };
    build.recheck(scope)?;
    let temporary = private_directory()?;
    let directory = temporary.path().canonicalize()?;
    let script = directory.join("model.gradle");
    let output = directory.join("report.json");
    fs::File::create_new(&script)?.write_all(source.as_bytes())?;
    let mut command = command(
        scope,
        &build.root,
        &build.executable,
        &build.origin.selection,
    )?;
    let mut property = std::ffi::OsString::from(property);
    property.push(&output);
    command.arg("-I").arg(script).arg(property);
    if let Some(allowed) = participants {
        let manifest = fs::File::create_new(directory.join("participants.json"))?;
        serde_json::to_writer(manifest, allowed)?;
        test_script(&mut command, &directory)?;
    }
    command.arg(task);
    execute(command, true, cancelled, executor).await?;
    Ok((report_bytes(&output)?, temporary))
}

pub(super) fn report_bytes(output: &Path) -> Result<Vec<u8>> {
    let missing = i18n::t(
        "Gradle returned no usable project model. Check the distribution version and build plugins.",
    );
    check_file(output).ok().context(missing)?;
    let file = fs::File::open(output).ok().context(missing)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= REPORT_LIMIT as u64,
        "{missing}"
    );
    let mut bytes = Vec::new();
    file.take(REPORT_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= REPORT_LIMIT, "{missing}");
    Ok(bytes)
}

type InputHashes = BTreeMap<PathBuf, Option<FileInput>>;
type ObservedInputs = BTreeMap<PathBuf, Result<FileInput>>;

pub(super) fn observe_inputs(
    scope: &Scope,
    root: &Path,
    known: &InputHashes,
    allowed: &BTreeSet<PathBuf>,
) -> ObservedInputs {
    let mut budgets = BTreeMap::new();
    let mut inputs = BTreeMap::new();
    for file in scope.files.files(false, 0) {
        if file.is_private || file.is_external {
            continue;
        }
        let relative = file.path.as_std_path();
        if !is_control(&relative) {
            continue;
        }
        let path = scope.worktree.join(relative);
        if known.contains_key(&path) || !scope.access.allows(&path) {
            continue;
        }
        // Candidate builds share a worktree, not a budget. A failure in an
        // unrelated build must not prevent discovery of the actual graph.
        let owner = path
            .ancestors()
            .find_map(|directory| {
                if directory == root {
                    Some(root)
                } else {
                    allowed.get(directory).map(PathBuf::as_path)
                }
            })
            .unwrap_or(&scope.worktree);
        let remaining = budgets.entry(owner).or_insert(64 * 1024 * 1024);
        let digest = hash(&path, remaining);
        inputs.insert(path, digest);
    }
    inputs
}

pub(super) fn member_inputs(
    before: ObservedInputs,
    root: &Path,
    includes: &[IncludedBuild],
) -> Result<InputHashes> {
    let members = includes
        .iter()
        .map(|build| build.directory.as_path())
        .collect::<BTreeSet<_>>();
    before
        .into_iter()
        .filter(|(path, _)| {
            path.starts_with(root) || path.ancestors().any(|ancestor| members.contains(ancestor))
        })
        .map(|(path, digest)| Ok((path, Some(digest?))))
        .collect()
}

pub(super) async fn import(
    scope: Scope,
    build: GradleImport,
    cancelled: Receiver<()>,
    executor: BackgroundExecutor,
) -> Result<GradleProject> {
    let allowed = composite::participants(&scope, &build.root)?;
    // An included build can be a sibling, and its role is only known after
    // Gradle has evaluated settings. Never stamp a pre-edit report with the
    // contents read for the first time after that evaluation.
    let before = observe_inputs(&scope, &build.root, &build.origin.inputs, &allowed);
    let (bytes, directory) = export(
        &scope,
        &build,
        Export::Project(&allowed),
        cancelled,
        executor,
    )
    .await?;
    let report = Report::load(
        &build.root,
        &bytes,
        &directory.path().canonicalize()?,
        &allowed,
    )?;
    let mut model = build.finish(scope.tree, report, Some(&scope))?;
    let captured = member_inputs(before, &model.root, &model.included_builds)?;
    ensure!(
        !scope.dirty.iter().any(|path| model.owns(path))
            && captured.iter().all(|(path, digest)| model
                .origin
                .inputs
                .get(path)
                .is_none_or(|value| value == digest)),
        "{}",
        stale()
    );
    model.origin.inputs.extend(captured);
    // Enforce the aggregate byte limit once, across all actual participants.
    model
        .origin
        .recheck(&scope, &model.root, &model.executable)?;
    Ok(model)
}

pub(super) async fn run(
    scope: Scope,
    model: &GradleProject,
    task: String,
    cancelled: Receiver<()>,
    executor: BackgroundExecutor,
) -> Result<()> {
    model
        .origin
        .recheck(&scope, &model.root, &model.executable)?;
    let temporary = private_directory()?;
    let mut command = command(
        &scope,
        &model.root,
        &model.executable,
        &model.origin.selection,
    )?;
    composite::bind_task(&mut command, temporary.path(), model, &task, None)?;
    command.arg(task);
    execute(command, false, cancelled, executor).await
}
