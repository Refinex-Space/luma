use super::*;
use anyhow::Context as _;
use futures::{StreamExt, TryStreamExt, stream};
use lsp::LanguageServer;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

// Eclipse resolves the entire workspace classpath on its first source-root
// query. Keep this budget separate from interactive requests and incremental edits.
const SOURCE_ROOT_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaImportProgress {
    Discovering,
    SourceRoots { modules: usize },
    Classpaths { completed: usize, total: usize },
    Verifying,
}

const KEYS: &[&str] = &[
    "org.eclipse.jdt.ls.core.natureIds",
    "org.eclipse.jdt.ls.core.classpathEntries",
    "org.eclipse.jdt.ls.core.outputPath",
    "org.eclipse.jdt.ls.core.vm.location",
    "org.eclipse.jdt.core.compiler.source",
    "org.eclipse.jdt.core.compiler.compliance",
    "org.eclipse.jdt.core.compiler.codegen.targetPlatform",
];

#[derive(Deserialize)]
struct SourcePaths {
    status: bool,
    data: Option<Vec<SourcePath>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourcePath {
    path: PathBuf,
    project_name: String,
}

#[derive(Deserialize)]
struct Settings {
    #[serde(rename = "org.eclipse.jdt.ls.core.natureIds")]
    natures: Vec<String>,
    #[serde(rename = "org.eclipse.jdt.ls.core.classpathEntries")]
    entries: Vec<Entry>,
    #[serde(rename = "org.eclipse.jdt.ls.core.outputPath")]
    output: Option<PathBuf>,
    #[serde(rename = "org.eclipse.jdt.ls.core.vm.location")]
    vm_location: Option<PathBuf>,
    #[serde(rename = "org.eclipse.jdt.core.compiler.source")]
    source: Option<String>,
    #[serde(rename = "org.eclipse.jdt.core.compiler.compliance")]
    compliance: Option<String>,
    #[serde(rename = "org.eclipse.jdt.core.compiler.codegen.targetPlatform")]
    target: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    kind: u8,
    path: Option<PathBuf>,
    output: Option<PathBuf>,
    #[serde(default)]
    attributes: BTreeMap<String, String>,
}

impl Entry {
    fn is(&self, attribute: &str) -> bool {
        self.attributes
            .get(attribute)
            .is_some_and(|value| value == "true")
    }

    fn source_root(
        &self,
        path: PathBuf,
        directory: &Path,
        project: JavaProjectKind,
    ) -> JavaSourceRoot {
        let relative = path.strip_prefix(directory).unwrap_or(&path);
        let generated = if self.is("m2e-apt") || self.is("generated") {
            Some(JavaOrigin::Jdt)
        } else if relative.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some(
                    "generated"
                        | "generated-sources"
                        | "generated-test-sources"
                        | "generated-resources"
                        | "generated-test-resources"
                )
            )
        }) {
            Some(JavaOrigin::Convention)
        } else {
            None
        };
        // CPE_SOURCE includes resource folders. The protocol drops Eclipse exclusion filters.
        let (kind, kind_origin) = if self.is("m2e-apt") {
            (JavaRootKind::Source, JavaOrigin::Jdt)
        } else if path.file_name().is_some_and(|name| name == "resources")
            || relative.components().any(|part| {
                matches!(
                    part.as_os_str().to_str(),
                    Some("generated-resources" | "generated-test-resources")
                )
            })
        {
            (JavaRootKind::Resource, JavaOrigin::Convention)
        } else if matches!(project, JavaProjectKind::Plain | JavaProjectKind::Eclipse) {
            (JavaRootKind::Source, JavaOrigin::Jdt)
        } else if path.ends_with("java") || path.ends_with("src") || generated.is_some() {
            (JavaRootKind::Source, JavaOrigin::Convention)
        } else {
            (JavaRootKind::Unknown, JavaOrigin::Unknown)
        };
        JavaSourceRoot {
            path,
            kind,
            kind_origin,
            test: self.is("test")
                || self
                    .attributes
                    .get("gradle_scope")
                    .is_some_and(|scope| scope == "test"),
            source_set: self.attributes.get("gradle_scope").cloned(),
            generated,
            output: self.output.clone().filter(|path| absolute(path)),
        }
    }
}

impl Settings {
    fn module(
        self,
        root: &Path,
        directory: PathBuf,
        names: &BTreeMap<PathBuf, BTreeSet<String>>,
    ) -> Result<JavaModule> {
        let has = |nature: &str| self.natures.iter().any(|name| name == nature);
        ensure!(
            has("org.eclipse.jdt.core.javanature"),
            "JDT has not imported a Java project yet"
        );
        let kind = if has("org.eclipse.m2e.core.maven2Nature") {
            JavaProjectKind::Maven
        } else if has("org.eclipse.buildship.core.gradleprojectnature") {
            JavaProjectKind::Gradle
        } else if has("org.eclipse.jdt.ls.unmanagedFolderNature") {
            JavaProjectKind::Plain
        } else {
            JavaProjectKind::Eclipse
        };
        let mut module = JavaModule {
            kind,
            output: self.output.filter(|path| absolute(path)),
            compiler: JavaCompilerSettings {
                vm_location: self.vm_location.filter(|path| absolute(path)),
                source: self.source,
                compliance: self.compliance,
                target: self.target,
            },
            ..container(directory)
        };
        let mut candidates = BTreeSet::new();
        for entry in self.entries {
            let Some(path) = entry.path.as_ref() else {
                module.unresolved_entries += 1;
                continue;
            };
            let test = entry.is("test");
            let scope = entry
                .attributes
                .get("maven.scope")
                .or_else(|| entry.attributes.get("gradle_scope"))
                .cloned();
            match entry.kind {
                1 if absolute(path) => module.libraries.push(JavaLibrary {
                    binary: path.clone(),
                    sources: None,
                    scope,
                    test,
                }),
                2 => {
                    // CPE_PROJECT is an Eclipse workspace path even on Windows.
                    let project = path
                        .to_str()
                        .unwrap_or_default()
                        .trim_start_matches(['/', '\\']);
                    if project.is_empty()
                        || project.contains(['/', '\\'])
                        || matches!(project, "." | "..")
                    {
                        module.unresolved_entries += 1;
                        continue;
                    }
                    module.dependencies.push(JavaModuleReference {
                        project: project.to_owned(),
                        scope,
                        test,
                        without_test_code: entry.is("without_test_code"),
                    });
                }
                3 if absolute(path) && path.starts_with(root) => {
                    if let Some(projects) = names.get(path) {
                        candidates.extend(projects.iter().cloned());
                    }
                    module
                        .roots
                        .push(entry.source_root(path.clone(), &module.directory, kind));
                }
                _ => module.unresolved_entries += 1,
            }
        }
        if candidates.len() == 1 {
            module.name = candidates.pop_first();
        }
        Ok(module)
    }
}

fn container(directory: PathBuf) -> JavaModule {
    JavaModule {
        directory,
        name: None,
        kind: JavaProjectKind::Container,
        roots: Vec::new(),
        output: None,
        dependencies: Vec::new(),
        libraries: Vec::new(),
        compiler: JavaCompilerSettings::default(),
        unresolved_entries: 0,
    }
}

pub(super) fn local_path(uri: &str, root: &Path) -> Option<PathBuf> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file"
        || url.host_str().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    (absolute(&path) && path.starts_with(root)).then_some(path)
}

pub(crate) fn default_sdk(configuration: &Value) -> Option<PathBuf> {
    let runtimes = configuration
        .pointer("/java/configuration/runtimes")?
        .as_array()?;
    let mut defaults = runtimes
        .iter()
        .filter(|runtime| runtime.get("default") == Some(&Value::Bool(true)));
    let path = PathBuf::from(defaults.next()?.get("path")?.as_str()?);
    (defaults.next().is_none() && absolute(&path)).then_some(path)
}

async fn command<T: DeserializeOwned>(
    server: &LanguageServer,
    name: &'static str,
    arguments: Vec<Value>,
) -> Result<T> {
    let timeout = if name == "java.project.listSourcePaths" {
        SOURCE_ROOT_TIMEOUT
    } else {
        Duration::from_secs(30)
    };
    let response = server
        .request::<lsp::request::ExecuteCommand>(
            lsp::ExecuteCommandParams {
                command: name.into(),
                arguments,
                ..Default::default()
            },
            timeout,
        )
        .await;
    if matches!(response, util::ConnectionResult::Timeout) {
        anyhow::bail!("{name} timed out");
    }
    let value = response
        .into_response()
        .map_err(|_| anyhow::anyhow!("{name} failed"))?
        .with_context(|| format!("{name} returned no project data"))?;
    serde_json::from_value(value).map_err(|_| anyhow::anyhow!("Invalid response to {name}"))
}

pub(super) async fn project_directories(
    server: &LanguageServer,
    root: &Path,
    include_non_java: bool,
) -> Result<BTreeSet<PathBuf>> {
    let arguments = if include_non_java {
        vec![json!({"includeNonJava":true})]
    } else {
        Vec::new()
    };
    let all: Vec<String> = command(server, "java.project.getAll", arguments).await?;
    Ok(all.iter().filter_map(|uri| local_path(uri, root)).collect())
}

pub(super) struct Import {
    pub progress: Option<async_channel::Sender<JavaImportProgress>>,
    pub server: Arc<LanguageServer>,
    pub root: Arc<Path>,
    pub revision: u64,
    pub previous: Option<Arc<JavaProjectSnapshot>>,
    pub changed: Option<BTreeSet<PathBuf>>,
    pub deleted: BTreeSet<PathBuf>,
    pub default_sdk: Option<PathBuf>,
}

impl Import {
    pub(super) async fn recover(
        mut self,
        required: &BTreeSet<PathBuf>,
        confirmed: bool,
    ) -> Result<JavaProjectSnapshot> {
        self.changed = None;
        let previous = self.previous.clone();
        let snapshot = self.run().await?;
        let imported = snapshot
            .modules()
            .filter(|module| module.kind != JavaProjectKind::Container)
            .map(|module| module.directory.clone())
            .collect::<BTreeSet<_>>();
        // M2E can add the second Java nature while the first module's settings
        // are in flight. Never publish that one-module intermediate result.
        ensure!(
            !imported.is_empty() && required.is_subset(&imported),
            "Waiting for JDT project import"
        );
        // A projectConfigurationsUpdate notification has no response. The
        // local revision advances even when the server never observes it.
        ensure!(
            confirmed || previous.is_none_or(|old| old.modules != snapshot.modules),
            "{}",
            super::store::unconfirmed()
        );
        Ok(snapshot)
    }

    pub(super) async fn run(self) -> Result<JavaProjectSnapshot> {
        let server = self.server.clone();
        let deadline = server.request_timer(IMPORT_TIMEOUT);
        futures::pin_mut!(deadline);
        let load = self.load();
        futures::pin_mut!(load);
        match futures::future::select(load, deadline).await {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right(_) => anyhow::bail!("Java project import timed out"),
        }
    }

    async fn load(self) -> Result<JavaProjectSnapshot> {
        let Self {
            progress,
            server,
            root,
            revision,
            previous,
            changed,
            deleted,
            default_sdk,
        } = self;
        let report = |phase| -> Result<()> {
            if let Some(updates) = &progress {
                updates.try_send(phase).context("Java import cancelled")?;
            }
            Ok(())
        };
        let mut modules = BTreeMap::new();
        let mut full_import = false;
        let mut requests = BTreeMap::new();
        if let (Some(previous), Some(changed)) = (&previous, &changed)
            && !changed.is_empty()
            && changed.iter().all(|path| {
                previous
                    .module(path)
                    .is_some_and(|module| module.kind != JavaProjectKind::Container)
            })
        {
            modules.clone_from(&previous.modules);
            for path in previous.graph.affected(changed) {
                let uri = Url::from_directory_path(&path)
                    .map_err(|_| anyhow::anyhow!("Invalid Java project directory"))?;
                requests.insert(path, uri.to_string());
            }
        } else {
            full_import = true;
            let java: Vec<String> = command(&server, "java.project.getAll", vec![]).await?;
            let all: Vec<String> = command(
                &server,
                "java.project.getAll",
                vec![json!({"includeNonJava": true})],
            )
            .await?;
            for uri in java {
                if let Some(path) = local_path(&uri, &root) {
                    requests.insert(path, uri);
                }
            }
            ensure!(
                !requests.is_empty() || (previous.is_some() && !deleted.is_empty()),
                "Waiting for JDT project import"
            );
            let all = all
                .iter()
                .filter_map(|uri| local_path(uri, &root))
                .collect::<BTreeSet<_>>();
            ensure!(
                requests.keys().all(|path| all.contains(path)),
                "JDT project list changed during import"
            );
            if let Some(previous) = &previous {
                for module in previous
                    .modules()
                    .filter(|module| module.kind != JavaProjectKind::Container)
                {
                    ensure!(
                        requests.contains_key(&module.directory)
                            != deleted.contains(&module.directory),
                        "Waiting for JDT to confirm project removal"
                    );
                }
            }
            // A non-Java project may be unrelated. Only retain actual containing projects.
            for path in requests.keys() {
                for parent in path
                    .ancestors()
                    .skip(1)
                    .take_while(|path| path.starts_with(&root))
                {
                    if all.contains(parent) && !requests.contains_key(parent) {
                        modules
                            .entry(parent.to_owned())
                            .or_insert_with(|| Arc::new(container(parent.to_owned())));
                    }
                }
            }
        }
        if !requests.is_empty() {
            // Classpath events retain project identity. Import and removal events
            // rebuild the name map, including names that differ from the folder.
            let reuse_names = requests.keys().all(|directory| {
                modules
                    .get(directory)
                    .is_some_and(|module| module.name.is_some())
            });
            let mut names = BTreeMap::<PathBuf, BTreeSet<String>>::new();
            if !reuse_names {
                report(JavaImportProgress::SourceRoots {
                    modules: requests.len(),
                })?;
                let source_paths: SourcePaths =
                    command(&server, "java.project.listSourcePaths", vec![]).await?;
                ensure!(source_paths.status, "JDT source paths unavailable");
                for source in source_paths.data.context("JDT source paths missing")? {
                    if !source.project_name.is_empty() && source.path.starts_with(&root) {
                        names
                            .entry(source.path)
                            .or_default()
                            .insert(source.project_name);
                    }
                }
            }
            let total = requests.len();
            let mut completed = 0;
            report(JavaImportProgress::Classpaths { completed, total })?;
            let results = stream::iter(requests)
                .map(|(path, uri)| {
                    let server = server.clone();
                    async move {
                        let settings: Settings = command(
                            &server,
                            "java.project.getSettings",
                            vec![json!(uri), json!(KEYS)],
                        )
                        .await?;
                        Ok::<_, anyhow::Error>((path, settings))
                    }
                })
                .buffer_unordered(4);
            futures::pin_mut!(results);
            while let Some((path, settings)) = results.try_next().await? {
                completed += 1;
                if completed == total || completed % 8 == 0 {
                    report(JavaImportProgress::Classpaths { completed, total })?;
                }
                let mut module = settings.module(&root, path.clone(), &names)?;
                if reuse_names && let Some(previous) = modules.get(&path) {
                    module.name.clone_from(&previous.name);
                    if **previous == module {
                        continue;
                    }
                }
                modules.insert(path, Arc::new(module));
            }
        }
        if full_import {
            // A large Maven import can gain or lose Java natures while settings
            // are in flight, without an accompanying classpath notification.
            report(JavaImportProgress::Verifying)?;
            let current = project_directories(&server, &root, false).await?;
            ensure!(
                current.iter().eq(modules
                    .iter()
                    .filter(|(_, module)| module.kind != JavaProjectKind::Container)
                    .map(|(directory, _)| directory)),
                "JDT project list changed during import"
            );
        }
        Ok(JavaProjectSnapshot::index(
            revision,
            root,
            default_sdk,
            modules,
        ))
    }
}

#[derive(Deserialize)]
struct Attachment {
    attributes: Option<AttachmentAttributes>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AttachmentAttributes {
    pub(crate) jar_path: PathBuf,
    pub(crate) source_attachment_path: Option<PathBuf>,
}

pub(crate) async fn source_attachment(
    server: &LanguageServer,
    class_uri: &str,
) -> Result<AttachmentAttributes> {
    let result: Attachment = command(
        server,
        "java.project.resolveSourceAttachment",
        vec![json!({"classFileUri":class_uri})],
    )
    .await?;
    let attributes = result
        .attributes
        .context("JDT could not resolve the containing archive")?;
    Ok(attributes)
}

impl JavaProjectSnapshot {
    pub(crate) fn resolve_source_path(&self, archive: &Path, path: &Path) -> PathBuf {
        // Eclipse workspace paths begin with the logical project name. A nested
        // archive's parent directory need not be that project's content root.
        let mut parts = path.components();
        if parts.next() == Some(Component::RootDir)
            && let Some(Component::Normal(name)) = parts.next()
            && let Some(module) = self
                .owners(archive)
                .iter()
                .filter_map(|owner| self.module(&owner.module))
                .find(|module| {
                    module
                        .name
                        .as_deref()
                        .is_some_and(|project| project == name)
                })
        {
            return module.directory.join(parts.as_path());
        }
        path.to_path_buf()
    }
}

pub(super) async fn class_origin(
    server: &LanguageServer,
    snapshot: &JavaProjectSnapshot,
    module: &Path,
    class_uri: &str,
) -> Result<JavaLibrary> {
    let uri = Url::parse(class_uri)?;
    ensure!(
        uri.scheme() == "jdt" && uri.host_str() == Some("contents"),
        "Expected a JDT class URI"
    );
    let project = snapshot.module(module).context("Unknown Java module")?;
    let attributes = source_attachment(server, class_uri).await?;
    let mut library = project
        .libraries
        .iter()
        .find(|library| library.binary == attributes.jar_path)
        .context("JDT archive is not on this module's classpath")?
        .clone();
    library.sources = None;
    if let Some(path) = attributes
        .source_attachment_path
        .filter(|path| !path.as_os_str().is_empty())
    {
        let sources = snapshot.resolve_source_path(&attributes.jar_path, &path);
        ensure!(absolute(&sources), "Invalid JDT source attachment");
        library.sources = Some(sources);
    }
    Ok(library)
}
