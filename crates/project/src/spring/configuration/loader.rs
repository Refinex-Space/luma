use super::*;
use crate::java_project::{JavaPathKind, JavaProjectSnapshot, JavaRootKind};
use crate::spring::{Modules, service::Launch};
use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};
use serde::Serialize;
use std::{sync::Weak, time::Duration};
use util::{paths::SanitizedPath, rel_path::RelPath};
use worktree::{Snapshot, WorktreeSettings};

const MAX_FILES: usize = 1024;
const MAX_INPUT: usize = 16 * 1024 * 1024;
const MAX_OUTPUT: u64 = 12 * 1024 * 1024;

#[derive(Deserialize)]
struct Site {
    id: usize,
    range: lsp::Range,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    key: String,
    site: Site,
    document: usize,
    profile: Option<String>,
    value_id: u64,
    control: Option<String>,
    shape: String,
    invalid_types: Vec<String>,
    cloud: Option<cloud::Value>,
}
#[derive(Deserialize)]
struct Link {
    key: String,
    site: Site,
    kind: BindingKind,
    ty: Option<String>,
}
#[derive(Deserialize)]
struct Extra {
    name: String,
    site: Site,
}
#[derive(Deserialize)]
struct Issue {
    key: Option<String>,
    site: Site,
    kind: IssueKind,
}
#[derive(Deserialize, Default)]
struct Reply {
    entries: Vec<Entry>,
    bindings: Vec<Link>,
    sources: Vec<Extra>,
    issues: Vec<Issue>,
    omitted: usize,
    #[serde(rename = "bootstrapOmitted", default)]
    bootstrap_omitted: usize,
}

#[derive(Serialize)]
struct File {
    id: usize,
    name: String,
    content: String,
    #[serde(skip)]
    lines: Vec<u32>,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    module: String,
    #[serde(skip)]
    role: Role,
    #[serde(skip)]
    resource: PathBuf,
    #[serde(skip)]
    label: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Java,
    Metadata,
    Application,
    Config,
    Bootstrap,
    BootstrapConfig,
    Additional,
}

impl Role {
    fn bootstrap(self) -> bool {
        matches!(self, Self::Bootstrap | Self::BootstrapConfig)
    }
}

impl File {
    fn location(&self, site: &Site) -> Option<Location> {
        let valid = |p: Position| {
            self.lines
                .get(p.line as usize)
                .is_some_and(|length| p.character <= *length)
        };
        (site.id == self.id
            && site.range.start <= site.range.end
            && valid(site.range.start)
            && valid(site.range.end))
        .then(|| Location {
            path: self.path.clone(),
            range: site.range,
        })
    }
}

pub(super) struct Input {
    pub index: Arc<BeanIndex>,
    pub generation: u64,
    pub project: Arc<JavaProjectSnapshot>,
    pub modules: Arc<Modules>,
    pub launch: Launch,
    pub cache: metadata::Cache,
    pub fs: Arc<dyn fs::Fs>,
    pub other_roots: Vec<PathBuf>,
    pub settings: WorktreeSettings,
    pub lifetime: Weak<()>,
    pub executor: gpui::BackgroundExecutor,
    pub snapshot: Snapshot,
    pub scan: async_channel::Sender<super::super::Scan>,
}

fn property_source(name: &str) -> Option<&str> {
    let name = name
        .strip_prefix("classpath:")?
        .strip_prefix('/')
        .unwrap_or(name.strip_prefix("classpath:")?);
    (name.len() < 256
        && name.ends_with(".properties")
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        }))
    .then_some(name)
}

impl Input {
    fn check(&self) -> Result<()> {
        ensure!(
            self.lifetime.strong_count() != 0,
            "Spring configuration changed"
        );
        Ok(())
    }

    fn eligible(&self, path: &Path) -> bool {
        super::super::owned_path(&self.project.root, &self.other_roots, path)
            && graph::visible_source(&self.snapshot, &self.settings, &self.project.root, path)
    }

    fn candidates(&self) -> Result<BTreeMap<PathBuf, (String, Role)>> {
        let mut paths = BTreeMap::new();
        let mut extras = Vec::new();
        for bean in self.index.beans.iter().filter(|b| !b.test && !b.factory) {
            let mut relevant = bean.injections.iter().any(|p| p.value);
            for annotation in &bean.annotations {
                if matches!(
                    annotation.ty.as_str(),
                    "org.springframework.boot.context.properties.ConfigurationProperties"
                        | "org.springframework.boot.context.properties.EnableConfigurationProperties"
                        | "org.springframework.context.annotation.PropertySource"
                        | "org.springframework.context.annotation.PropertySources"
                ) {
                    relevant = true;
                    if annotation.ty == "org.springframework.context.annotation.PropertySource" {
                        for name in annotation
                            .attributes
                            .get("value")
                            .into_iter()
                            .flatten()
                            .filter_map(|v| property_source(&v.name))
                        {
                            extras.push((bean.module.as_str(), name));
                        }
                    }
                }
            }
            if relevant && self.eligible(&bean.location.path) {
                paths.insert(
                    bean.location.path.clone(),
                    (bean.module.clone(), Role::Java),
                );
            }
        }
        let mut inspected = 0;
        for module in self.modules.values() {
            let Some(java) = self.project.module(&module.directory) else {
                continue;
            };
            for root in java.roots.iter().filter(|r| {
                r.kind == JavaRootKind::Resource && !r.test && module.owns_source_root(&r.path)
            }) {
                self.check()?;
                let base = &root.path;
                if !self.eligible(base) {
                    continue;
                }
                for (dir, role) in [
                    (base.clone(), Role::Application),
                    (base.join("config"), Role::Config),
                ] {
                    if !self.eligible(&dir)
                        || !dir
                            .canonicalize()
                            .is_ok_and(|actual| SanitizedPath::new(&actual).as_path() == dir)
                    {
                        continue;
                    }
                    for entry in std::fs::read_dir(&dir)? {
                        inspected += 1;
                        ensure!(inspected <= 16000, "Spring resource listing limit");
                        let path = entry?.path();
                        if super::super::is_configuration_file(&path) && self.eligible(&path) {
                            let role = if path
                                .file_stem()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.starts_with("bootstrap"))
                            {
                                if role == Role::Config {
                                    Role::BootstrapConfig
                                } else {
                                    Role::Bootstrap
                                }
                            } else {
                                role
                            };
                            paths.insert(path, (module.name.clone(), role));
                        }
                    }
                }
                for file in [
                    "spring-configuration-metadata.json",
                    "additional-spring-configuration-metadata.json",
                ] {
                    let path = base.join("META-INF").join(file);
                    if self.eligible(&path) && path.is_file() {
                        paths.insert(path, (module.name.clone(), Role::Metadata));
                    }
                }
                for (owner, name) in &extras {
                    if !self.index.visible(owner, false, &module.name, false) {
                        continue;
                    }
                    let path = base.join(name);
                    if self.eligible(&path) && path.is_file() {
                        paths
                            .entry(path)
                            .and_modify(|(_, role)| {
                                if role.bootstrap() {
                                    *role = Role::Additional;
                                }
                            })
                            .or_insert_with(|| (module.name.clone(), Role::Additional));
                    }
                }
            }
        }
        ensure!(paths.len() <= MAX_FILES, "Spring configuration file limit");
        Ok(paths)
    }

    async fn files(&self, omitted: &mut usize) -> Result<Vec<File>> {
        let candidates = self.candidates()?;
        let relative = |path: &Path| -> Result<Arc<RelPath>> {
            Ok(RelPath::new(
                path.strip_prefix(&self.project.root)?,
                self.snapshot.path_style(),
            )?
            .into())
        };
        let mut pending = Vec::new();
        for path in candidates.keys() {
            let path = relative(path)?;
            if self.snapshot.entry_for_path(&path).is_none() {
                pending.push(path);
            }
        }
        let snapshot = if pending.is_empty() {
            self.snapshot.clone()
        } else {
            self.check()?;
            let (done, rx) = futures::channel::oneshot::channel();
            self.scan
                .send(super::super::Scan {
                    paths: pending,
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!("Spring worktree closed"))?;
            rx.await?
        };
        let mut files = Vec::new();
        let mut size = 0;
        for (path, (owner, role)) in candidates {
            self.check()?;
            if !graph::visible_source(&snapshot, &self.settings, &self.project.root, &path)
                || !snapshot
                    .entry_for_path(&relative(&path)?)
                    .is_some_and(|entry| entry.is_file() && !entry.is_ignored)
            {
                continue;
            }
            let kind = if role == Role::Java {
                JavaRootKind::Source
            } else {
                JavaRootKind::Resource
            };
            let [matched] = self.project.owners(&path) else {
                continue;
            };
            let Some(module) = self.project.module(&matched.module) else {
                continue;
            };
            let Some(root) = module
                .roots
                .iter()
                .filter(|r| path.starts_with(&r.path))
                .max_by_key(|r| r.path.components().count())
            else {
                continue;
            };
            if matched.kind != JavaPathKind::Root(kind)
                || root.test
                || module.name.as_deref() != Some(&owner)
                || !self
                    .modules
                    .values()
                    .any(|m| m.directory == module.directory && m.owns_source_root(&root.path))
            {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            let read = || -> Result<String> {
                ensure!(
                    path.symlink_metadata()?.is_file()
                        && SanitizedPath::new(&path.canonicalize()?).as_path() == path,
                    "External configuration source"
                );
                let file = std::fs::File::open(&path)?;
                ensure!(
                    super::super::verified_handle(&file, &path, &self.fs)?,
                    "Configuration source moved"
                );
                let mut text = String::new();
                let mut bounded = std::io::Read::take(file, 2 * 1024 * 1024 + 1);
                std::io::Read::read_to_string(&mut bounded, &mut text)?;
                ensure!(text.len() <= 2 * 1024 * 1024, "Large Spring source");
                Ok(text)
            };
            let Ok(content) = read() else {
                *omitted += 1;
                continue;
            };
            size += content.len();
            ensure!(size <= MAX_INPUT, "Spring configuration size limit");
            let lines = content
                .split('\n')
                .map(|l| l.trim_end_matches('\r').encode_utf16().count() as u32)
                .collect();
            files.push(File {
                id: files.len(),
                resource: path.strip_prefix(&root.path)?.to_path_buf(),
                label: format!(
                    "{} · {}",
                    owner,
                    path.strip_prefix(&module.directory)
                        .or_else(|_| path.strip_prefix(&self.project.root))?
                        .display()
                ),
                name,
                content,
                lines,
                path,
                module: owner,
                role,
            });
        }
        Ok(files)
    }

    async fn analyze(&self, files: &[File]) -> Result<Reply> {
        self.check()?;
        let (mut child, _home) = self.launch.start_reader(
            &self.project.root,
            &self.other_roots,
            "ConfigurationReader.java",
            include_str!("ConfigurationReader.java"),
            &self.lifetime,
        )?;
        let mut writer = child.stdin.take().context("Missing Spring input")?;
        let mut reader = child
            .stdout
            .take()
            .context("Missing Spring output")?
            .take(MAX_OUTPUT + 1);
        #[derive(Serialize)]
        struct Group {
            own: Vec<usize>,
            visible: Vec<usize>,
        }
        #[derive(Serialize)]
        struct Request<'a> {
            files: Vec<&'a File>,
            groups: Vec<Group>,
            cloud: bool,
            additional: Vec<usize>,
        }
        let mut groups = Vec::new();
        for module in self.modules.values() {
            let mut group = Group {
                own: Vec::new(),
                visible: Vec::new(),
            };
            for file in files.iter().filter(|f| f.role == Role::Java) {
                if file.module == module.name {
                    group.own.push(file.id);
                }
                if self.index.visible(&module.name, false, &file.module, false) {
                    group.visible.push(file.id);
                }
            }
            if !group.own.is_empty() {
                groups.push(group);
            }
        }
        ensure!(groups.len() <= 128, "Spring module limit");
        let message = serde_json::to_vec(&Request {
            files: files.iter().filter(|f| f.role != Role::Metadata).collect(),
            groups,
            cloud: true,
            additional: files
                .iter()
                .filter(|f| f.role == Role::Additional)
                .map(|f| f.id)
                .collect(),
        })?;
        for chunk in message.chunks(8192) {
            self.check()?;
            writer.write_all(chunk).await?;
        }
        writer.write_all(b"\n").await?;
        drop(writer);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;
        ensure!(
            bytes.len() <= MAX_OUTPUT as usize && child.status().await?.success(),
            "Incomplete Spring configuration reply"
        );
        self.check()?;
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid configuration reply"))
    }
}

impl Input {
    pub(super) async fn load(self) -> Result<ConfigurationIndex> {
        let mut omitted = self.index.omitted;
        let files = self.files(&mut omitted).await?;
        let timeout = async {
            for _ in 0..300 {
                self.executor.timer(Duration::from_millis(100)).await;
                self.check()?;
            }
            anyhow::bail!("Spring configuration timed out")
        };
        let reply = smol::future::race(self.analyze(&files), timeout).await;
        self.check()?;
        let limited = reply.is_err();
        let reply = reply.unwrap_or_default();
        let mut result = ConfigurationIndex {
            index: self.index.clone(),
            generation: self.generation,
            profiles: Vec::new(),
            modules: Vec::new(),
            limited,
            omitted: omitted.saturating_add(reply.omitted),
            models: BTreeMap::new(),
            cloud_models: BTreeMap::new(),
            owners: files
                .iter()
                .map(|file| (file.path.clone(), file.module.clone()))
                .collect(),
            consumers: BTreeMap::new(),
            positions: BTreeMap::new(),
        };
        let mut modules = self.modules.values().collect::<Vec<_>>();
        modules.sort_by_key(|module| {
            (
                !self
                    .index
                    .beans
                    .iter()
                    .any(|bean| bean.boot && bean.module == module.name),
                !module.boot,
                &module.name,
            )
        });
        let duplicates = reply
            .issues
            .iter()
            .filter(|issue| matches!(issue.kind, IssueKind::Duplicate | IssueKind::Conflict))
            .map(|issue| (issue.site.id, issue.site.range.start))
            .collect::<BTreeSet<_>>();
        for module in modules {
            self.check()?;
            let mut model = Model::default();
            let mut cloud = Model::default();
            cloud.incomplete = limited
                || reply.omitted > 0
                || (reply.bootstrap_omitted > 0
                    && files
                        .iter()
                        .any(|file| file.module == module.name && file.role.bootstrap()));
            // Imported locations can supersede packaged values. These names
            // are evidence of a missing layer, never permission to follow it.
            let unmodeled = reply.entries.iter().any(|entry| {
                matches!(
                    super::uniform(&entry.key).as_str(),
                    "spring.config.import"
                        | "spring.config.location"
                        | "spring.config.additionallocation"
                        | "spring.config.name"
                ) && files
                    .get(entry.site.id)
                    .is_some_and(|f| f.module == module.name && !f.role.bootstrap())
            });
            model.incomplete = unmodeled || reply.omitted > 0;

            self.cache
                .populate(module, &mut model, &self.lifetime, &self.project.root)
                .await?;
            let visible =
                |file: &&File| self.index.visible(&module.name, false, &file.module, false);
            for file in files
                .iter()
                .filter(visible)
                .filter(|f| f.role == Role::Metadata)
            {
                let catalog = metadata::Catalog::parse(file.content.as_bytes());
                if catalog.incomplete {
                    result.omitted += 1;
                    let invalid = model.property(&format!("〔{}〕", file.name));
                    invalid.setting.problems.push(Problem {
                        kind: IssueKind::Parse,
                        location: Location {
                            path: file.path.clone(),
                            range: Default::default(),
                        },
                    });
                }
                catalog.apply(&mut model, &file.label);
            }
            let owned = |id: usize| files.get(id).filter(visible);
            for binding in &reply.bindings {
                if let Some(file) = owned(binding.site.id).filter(|f| f.role == Role::Java)
                    && valid_key(&binding.key)
                    && let Some(location) = file.location(&binding.site)
                {
                    let value = &mut model.property(&binding.key).setting;
                    if value.metadata.is_none() && binding.kind == BindingKind::Field {
                        value.key.clone_from(&binding.key);
                        value.environment = environment_name(&binding.key);
                    }
                    let ty = binding
                        .ty
                        .clone()
                        .filter(|ty| ty.len() <= 512 && !ty.chars().any(char::is_control));
                    if value.ty.is_none() {
                        value.ty = ty.clone();
                    }
                    value.bindings.push(Binding {
                        kind: binding.kind,
                        ty,
                        location,
                    });
                }
            }
            for property in self.index.properties_for(&module.name) {
                let value = &mut model.property(&property.name).setting;
                if value
                    .bindings
                    .iter()
                    .any(|binding| binding.kind == BindingKind::Field)
                {
                    continue;
                }
                value.ty.get_or_insert_with(|| property.ty.clone());
                value.bindings.push(Binding {
                    kind: BindingKind::Field,
                    ty: Some(property.ty.clone()),
                    location: property.location.clone(),
                });
            }
            for issue in &reply.issues {
                if let Some(file) = owned(issue.site.id)
                    && !file.role.bootstrap()
                    && (file.module == module.name || file.role == Role::Java)
                    && let Some(location) = file.location(&issue.site)
                {
                    let key = issue
                        .key
                        .as_deref()
                        .filter(|name| valid_key(name))
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("〔{}〕", file.name));
                    model.property(&key).setting.problems.push(Problem {
                        kind: issue.kind,
                        location,
                    });
                    if matches!(issue.kind, IssueKind::Parse | IssueKind::Unsupported) {
                        model.incomplete = true;
                    }
                }
            }
            // A consumer can shadow a library's @PropertySource with a file
            // that it never declares. Probe names only, without sending a
            // second file to the reader or choosing a classpath winner.
            let roots = module.production_resource_roots().collect::<BTreeSet<_>>();
            let mut ambiguous = BTreeSet::new();
            let mut remaining = 16000usize;
            for file in files
                .iter()
                .filter(visible)
                .filter(|file| file.role == Role::Additional)
            {
                self.check()?;
                if roots.iter().any(|root|{
                    let candidate=root.join(&file.resource);
                    if candidate==file.path{return false;}
                    if remaining==0 || !self.eligible(&candidate){return true;}
                    remaining-=1;
                    !matches!(candidate.symlink_metadata(),Err(error) if error.kind()==std::io::ErrorKind::NotFound)
                }){
                    ambiguous.insert(file.id);
                    model.incomplete=true;
                }
            }
            for entry in &reply.entries {
                let Some(file) = owned(entry.site.id) else {
                    continue;
                };
                if !valid_key(&entry.key) || matches!(file.role, Role::Java | Role::Metadata) {
                    continue;
                }
                let Some(location) = file.location(&entry.site) else {
                    result.omitted += 1;
                    continue;
                };
                let mut extra = None;
                if file.role == Role::Additional {
                    // A suffix cannot establish classpath identity. Two copies
                    // of an identical resource in visible modules are ambiguous.
                    if ambiguous.contains(&file.id) {
                        if let Some(property) = model.keys.get_mut(&uniform(&entry.key)) {
                            property.setting.uncertain = true;
                        }
                        continue;
                    }
                    let mut candidates = reply.sources.iter().filter_map(|source| {
                        let reference = owned(source.site.id)?;
                        if reference.role != Role::Java
                            || file.resource != Path::new(&source.name)
                            || !source.name.ends_with(".properties")
                            || !self
                                .index
                                .visible(&reference.module, false, &file.module, false)
                        {
                            return None;
                        }
                        reference.location(&source.site)
                    });
                    extra = candidates.next();
                    if candidates.next().is_some() {
                        result.omitted += 1;
                        continue;
                    }
                    if extra.is_none() {
                        continue;
                    }
                } else if file.module != module.name {
                    continue;
                }
                let file_profile = file
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| {
                        s.strip_prefix(if file.role.bootstrap() {
                            "bootstrap-"
                        } else {
                            "application-"
                        })
                    })
                    .map(str::to_owned);
                if let Some(profile) = &file_profile {
                    if !profile_name(profile) {
                        result.omitted += 1;
                        continue;
                    }
                    if !file.role.bootstrap() {
                        result.profiles.push(profile.clone());
                    }
                }
                let condition = entry.profile.clone();
                if !file.role.bootstrap()
                    && let Some(expression) = &condition
                {
                    result.profiles.extend(
                        expression
                            .split(|c: char| "!&|(), ".contains(c))
                            .filter(|s| profile_name(s))
                            .map(str::to_owned),
                    );
                }
                let profile = match (&file_profile, &condition) {
                    (Some(file), Some(document)) => Some(format!("{file} & ({document})")),
                    (file, document) => file.clone().or_else(|| document.clone()),
                };
                let priority = if file.role == Role::Additional {
                    0
                } else {
                    let location = if matches!(file.role, Role::Config | Role::BootstrapConfig) {
                        4
                    } else {
                        0
                    };
                    location
                        + if file.name.ends_with(".properties") {
                            3
                        } else if file.name.ends_with(".yml") {
                            2
                        } else {
                            1
                        }
                };
                let definition = Definition {
                    source: Source {
                        name: file.name.clone(),
                        path_label: file.label.clone(),
                        document: entry.document.saturating_add(1),
                        profile,
                        location: Some(location),
                    },
                    file_profile,
                    condition,
                    control: entry.control.clone(),
                    priority,
                    order: file.id,
                    value_id: entry.value_id,
                    shape: entry.shape.clone(),
                    invalid_types: entry.invalid_types.clone(),
                    cloud: None,
                };
                if file.role != Role::Additional {
                    let recorded = cloud::record(
                        &mut cloud,
                        &entry.key,
                        &definition,
                        entry.cloud.as_ref(),
                        duplicates.contains(&(file.id, entry.site.range.start)),
                    );
                    if file.role.bootstrap() {
                        // Legacy bootstrap is only a candidate for Cloud. It must not
                        // participate in Boot diagnostics, comparison or completions.
                        if recorded {
                            let positions = result.positions.entry(file.path.clone()).or_default();
                            if positions.len() < 32_768 {
                                positions.push((entry.site.range, entry.key.clone()));
                            } else {
                                cloud.incomplete = true;
                            }
                        }
                        continue;
                    }
                }
                let property = model.property(&entry.key);
                if let Some(location) = extra
                    && !property
                        .setting
                        .bindings
                        .iter()
                        .any(|b| b.location == location)
                {
                    property.setting.bindings.push(Binding {
                        kind: BindingKind::PropertySource,
                        location,
                        ty: None,
                    });
                }
                property.definitions.push(definition);
            }
            if unmodeled {
                for property in model
                    .keys
                    .values_mut()
                    .filter(|property| !property.definitions.is_empty())
                {
                    property.setting.uncertain = true;
                }
            }
            model.validate();
            for (key, property) in &model.keys {
                let setting = &property.setting;
                for location in setting
                    .bindings
                    .iter()
                    .map(|b| &b.location)
                    .chain(
                        property
                            .definitions
                            .iter()
                            .filter_map(|d| d.source.location.as_ref()),
                    )
                    .chain(setting.problems.iter().map(|p| &p.location))
                {
                    if !property.definitions.is_empty() {
                        let owners = result.consumers.entry(location.path.clone()).or_default();
                        if owners.last() != Some(&module.name) {
                            owners.push(module.name.clone());
                        }
                    }
                    let positions = result.positions.entry(location.path.clone()).or_default();
                    if positions.len() < 32_768 {
                        positions.push((location.range, setting.key.clone()));
                    } else {
                        model.incomplete = true;
                    }
                }
                if key.starts_with("spring.profiles.") {
                    for definition in &property.definitions {
                        if let Some(names) = definition
                            .control
                            .as_ref()
                            .and_then(|s| selections(s, false).ok())
                        {
                            result.profiles.extend(names);
                        }
                    }
                }
            }
            if model.incomplete {
                result.omitted += 1;
            }
            result.modules.push(module.name.clone());
            result.cloud_models.insert(module.name.clone(), cloud);
            result.models.insert(module.name.clone(), model);
        }
        for positions in result.positions.values_mut() {
            positions.sort_unstable_by(|a, b| {
                (a.0.start, a.0.end, &a.1).cmp(&(b.0.start, b.0.end, &b.1))
            });
            positions.dedup();
        }
        result.profiles.sort();
        result.profiles.dedup();
        self.check()?;
        Ok(result)
    }
}
