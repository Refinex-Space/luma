//! Read-only local build structure. Executable paths, task lists, plugin
//! configuration and credentials are deliberately absent from this format.

use crate::{
    Project, WorktreeId,
    java_project::generated::Access,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::NamedTempFile;
use util::paths::SanitizedPath;

const FORMAT: u32 = 1;
pub(crate) const MAX_MODULES: usize = 4096;
pub(crate) const MAX_ROWS: usize = 100_000;
pub(crate) const RETAINED_LIMIT: usize = 32 * 1024 * 1024;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;
const EXPIRES: Duration = Duration::from_secs(30 * 24 * 3600);
const UNAVAILABLE: &str = "Local build snapshot unavailable";
const HEADER: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Tool {
    Maven,
    Gradle,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSnapshot {
    pub imported: SystemTime,
    pub modules: Vec<Module>,
}

/// Absolute paths are supplied by the current workspace, never by the file.
pub struct Restored {
    pub snapshot: BuildSnapshot,
    pub root: PathBuf,
    pub worktree: PathBuf,
    pub(crate) tree: WorktreeId,
    pub(crate) resident: usize,
    visibility: worktree::WorktreeSettings,
}

impl Restored {
    pub fn visibility_current(&self, cx: &App) -> bool {
        Access::visibility(self.tree, cx) == &self.visibility
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    pub name: String,
    pub id: String,
    pub build: String,
    pub directory: PathBuf,
    pub sources: Vec<Source>,
    pub dependencies: Vec<Dependency>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub directory: PathBuf,
    pub name: String,
    pub test: bool,
    pub resource: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    pub requested: String,
    pub selected: Option<String>,
    pub scope: String,
    /// Maven provides a tree in pre-order. Gradle only identifies direct
    /// edges (zero) and transitive edges of unknown depth (None).
    pub depth: Option<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    owner: String,
    tool: Tool,
    inputs: Vec<PathBuf>,
    digest: String,
    snapshot: BuildSnapshot,
}

fn relative(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        && path
            .to_str()
            .is_some_and(|value| value.len() <= 4096 && !value.contains(char::is_control))
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.chars().all(|ch| {
            ch.is_alphanumeric()
                || matches!(
                    ch,
                    '_' | '.' | '-' | '+' | ':' | ' ' | ',' | '(' | ')' | '[' | ']' | '$'
                )
        })
}

impl BuildSnapshot {
    pub(crate) fn new(modules: Vec<Module>) -> Self {
        Self {
            imported: SystemTime::now(),
            modules,
        }
    }

    fn resident(&self) -> usize {
        let mut bytes = size_of::<Restored>() + self.modules.capacity() * size_of::<Module>();
        for module in &self.modules {
            bytes += module.name.capacity()
                + module.id.capacity()
                + module.build.capacity()
                + module.directory.capacity()
                + module.sources.capacity() * size_of::<Source>()
                + module.dependencies.capacity() * size_of::<Dependency>();
            for source in &module.sources {
                bytes += source.name.capacity() + source.directory.capacity();
            }
            for edge in &module.dependencies {
                bytes += edge.requested.capacity()
                    + edge.scope.capacity()
                    + edge.selected.as_ref().map_or(0, String::capacity);
            }
        }
        bytes
    }

    fn validate(&self) -> Result<()> {
        let mut unique = BTreeSet::new();
        let mut identities = BTreeSet::new();
        let mut remaining = MAX_ROWS;
        ensure!(
            (1..=MAX_MODULES).contains(&self.modules.len())
                && self
                    .imported
                    .elapsed()
                    .ok()
                    .is_some_and(|age| age < EXPIRES),
            UNAVAILABLE
        );
        for module in &self.modules {
            remaining = remaining
                .checked_sub(1 + module.sources.len() + module.dependencies.len())
                .context(UNAVAILABLE)?;
            ensure!(
                relative(&module.directory)
                    && unique.insert(&module.directory)
                    && identities.insert(&module.id)
                    && label(&module.name)
                    && label(&module.id)
                    && label(&module.build)
                    && module
                        .sources
                        .iter()
                        .all(|entry| relative(&entry.directory) && label(&entry.name))
                    && module.dependencies.iter().all(|edge| label(&edge.requested)
                        && label(&edge.scope)
                        && edge.selected.as_deref().is_none_or(label)),
                UNAVAILABLE
            );
        }
        Ok(())
    }
}

/// Cache failures must not fail a live import or echo data from build files.
pub(crate) fn optional<T>(result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(_) => {
            log::debug!("{UNAVAILABLE}");
            None
        }
    }
}

#[derive(Clone)]
pub(crate) struct Owner {
    pub(crate) tree: WorktreeId,
    pub(crate) worktree: PathBuf,
    inode: u64,
    trust: WorktreeTrustVersion,
    access: Access,
    directory: PathBuf,
    roots: Vec<PathBuf>,
}

#[cfg(test)]
pub(crate) struct TestCache(pub PathBuf);

#[cfg(test)]
impl gpui::Global for TestCache {}

impl Owner {
    pub(crate) fn capture(project: &Project, tree: WorktreeId, cx: &App) -> Option<Self> {
        if !project.is_local() || project.is_shared() || project.fs().is_fake() {
            return None;
        }
        let trust = TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&project.worktree_store(), tree, cx)?;
        let handle = project.worktree_for_id(tree, cx)?;
        let folder = handle.read(cx);
        if !folder.is_local() || !folder.is_visible() || folder.is_single_file() {
            return None;
        }
        let worktree = folder.abs_path().to_path_buf();
        let inode = folder.root_entry()?.inode;
        #[cfg(test)]
        let base = cx.try_global::<TestCache>()?.0.clone();
        #[cfg(not(test))]
        let base = paths::temp_dir().clone();
        let directory = base.join("build-models");
        let roots = project.local_java_roots(cx);
        if roots
            .iter()
            .any(|tree| tree.starts_with(&directory) || directory.starts_with(tree))
        {
            return None;
        }
        Some(Self {
            tree,
            worktree,
            inode,
            trust,
            directory,
            roots,
            access: Access::new(project, tree, cx)?,
        })
    }

    pub(crate) fn current(&self, project: &Project, cx: &App) -> bool {
        project.is_local()
            && !project.is_shared()
            && project
                .worktree_for_id(self.tree, cx)
                .is_some_and(|handle| {
                    let folder = handle.read(cx);
                    folder.is_visible()
                        && folder.is_local()
                        && folder.abs_path().as_ref() == self.worktree
                        && folder
                            .root_entry()
                            .is_some_and(|entry| entry.inode == self.inode)
                })
            && TrustedWorktrees::try_get_global(cx).and_then(|store| {
                store
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), self.tree, cx)
            }) == Some(self.trust)
            && project.local_java_roots(cx) == self.roots
            && self.access.settings() == Access::visibility(self.tree, cx)
    }

    pub(crate) fn relative(&self, path: &Path) -> Result<PathBuf> {
        let key = path
            .strip_prefix(&self.worktree)
            .ok()
            .context(UNAVAILABLE)?;
        ensure!(
            relative(key) && (key.as_os_str().is_empty() || self.access.allows(path)),
            UNAVAILABLE
        );
        Ok(key.to_owned())
    }

    fn namespace(&self, tool: Tool) -> String {
        let mut digest = Sha256::new();
        digest.update(paths::data_dir().as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(self.worktree.as_os_str().as_encoded_bytes());
        digest.update(self.inode.to_le_bytes());
        digest.update([tool as u8]);
        format!("{:x}-", digest.finalize())
    }

    // Only the workspace can supply candidate root paths. A cache file cannot
    // instruct discovery to open a new project or even probe an arbitrary path.
    pub(crate) fn saved_keys(&self, tool: Tool) -> Result<BTreeSet<String>> {
        let mut keys = BTreeSet::new();
        if cache_directory(&self.directory, &self.roots, false)? {
            let prefix = self.namespace(tool);
            for entry in fs::read_dir(&self.directory)? {
                let name = entry?.file_name();
                if let Some(key) = name.to_str().and_then(|file| file.strip_suffix(".bin"))
                    && key.starts_with(&prefix)
                    && key.len() == prefix.len() + 64
                {
                    keys.insert(key.to_owned());
                    ensure!(keys.len() <= MAX_MODULES, UNAVAILABLE);
                }
            }
        }
        Ok(keys)
    }

    pub(crate) fn store(&self, tool: Tool, root: &Path) -> Result<Store> {
        let relative = self.relative(root)?;
        let suffix = Sha256::digest(relative.as_os_str().as_encoded_bytes());
        let key = format!("{}{suffix:x}", self.namespace(tool));
        let file = self.directory.join(format!("{key}.bin"));
        Ok(Store {
            owner: self.clone(),
            tool,
            key,
            file,
            root: relative,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pub(crate) owner: Owner,
    tool: Tool,
    pub(crate) key: String,
    file: PathBuf,
    root: PathBuf,
}

pub(crate) struct Proof {
    store: Store,
    inputs: Vec<PathBuf>,
    digest: String,
}

fn cache_directory(path: &Path, roots: &[PathBuf], create: bool) -> Result<bool> {
    ensure!(
        path.is_absolute()
            && !roots
                .iter()
                .any(|root| root.starts_with(path) || path.starts_with(root)),
        UNAVAILABLE
    );
    if !create && !path.try_exists()? {
        return Ok(false);
    }
    let mut missing = Vec::new();
    let mut directory = path;
    while !directory.try_exists()? {
        ensure!(create, UNAVAILABLE);
        missing.push(directory);
        directory = directory.parent().context(UNAVAILABLE)?;
    }
    ensure!(
        directory.symlink_metadata()?.is_dir()
            && SanitizedPath::new(&directory.canonicalize()?).as_path() == directory,
        UNAVAILABLE
    );
    for directory in missing.into_iter().rev() {
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(directory)
        };
        #[cfg(not(unix))]
        let created = fs::create_dir(directory);
        if let Err(error) = created
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        ensure!(
            directory.symlink_metadata()?.is_dir()
                && SanitizedPath::new(&directory.canonicalize()?).as_path() == directory,
            UNAVAILABLE
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = path.symlink_metadata()?;
        ensure!(
            metadata.mode() & 0o077 == 0 && metadata.uid() == rustix::process::geteuid().as_raw(),
            UNAVAILABLE
        );
    }
    Ok(true)
}

fn file(path: &Path) -> Result<Option<File>> {
    let Some(parent) = crate::maven::archive::Directory::root(path.parent().context(UNAVAILABLE)?)?
    else {
        return Ok(None);
    };
    parent.regular_file(
        path.file_name()
            .and_then(|name| name.to_str())
            .context(UNAVAILABLE)?,
    )
}

impl Store {
    pub(crate) fn restore(
        &self,
        accept: impl FnOnce(&[PathBuf], &BuildSnapshot) -> bool,
    ) -> Option<Restored> {
        let snapshot = optional(self.load_if(accept))??;
        Some(Restored {
            resident: snapshot.resident(),
            snapshot,
            root: self.owner.worktree.join(&self.root),
            worktree: self.owner.worktree.clone(),
            tree: self.owner.tree,
            visibility: self.owner.access.settings().clone(),
        })
    }

    pub(crate) fn recorded_inputs(
        &self,
        records: BTreeMap<&PathBuf, Option<[u8; 32]>>,
    ) -> Result<Proof> {
        ensure!(
            !records.is_empty() && records.len() <= MAX_MODULES * 10,
            UNAVAILABLE
        );
        let mut digest = Sha256::new();
        let mut inputs = Vec::with_capacity(records.len());
        for (file, hash) in records {
            let key = self.owner.relative(file)?;
            Self::append(&mut digest, &key, hash);
            inputs.push(key);
        }
        Ok(Proof {
            store: self.clone(),
            inputs,
            digest: format!("{:x}", digest.finalize()),
        })
    }

    pub(crate) fn inputs(&self, files: impl IntoIterator<Item = PathBuf>) -> Result<Proof> {
        let mut inputs = files
            .into_iter()
            .map(|path| self.owner.relative(&path))
            .collect::<Result<Vec<_>>>()?;
        inputs.sort();
        inputs.dedup();
        let digest = self.digest(&inputs)?;
        Ok(Proof {
            store: self.clone(),
            inputs,
            digest,
        })
    }

    fn append(digest: &mut Sha256, input: &Path, hash: Option<[u8; 32]>) {
        digest.update(input.as_os_str().as_encoded_bytes());
        digest.update([0, u8::from(hash.is_some())]);
        if let Some(hash) = hash {
            digest.update(hash);
        }
    }

    fn digest(&self, inputs: &[PathBuf]) -> Result<String> {
        ensure!(
            !inputs.is_empty()
                && inputs.len() <= MAX_MODULES * 10
                && inputs.windows(2).all(|pair| pair[0] < pair[1]),
            UNAVAILABLE
        );
        let mut remaining = MAX_INPUT_BYTES;
        let mut digest = Sha256::new();
        for input in inputs {
            let path = self.owner.worktree.join(input);
            ensure!(
                relative(input) && self.owner.relative(&path)? == *input,
                UNAVAILABLE
            );
            let name = input
                .file_name()
                .and_then(|value| value.to_str())
                .context(UNAVAILABLE)?;
            let valid = match self.tool {
                Tool::Maven => {
                    input.starts_with(&self.root)
                        && (name == "pom.xml"
                            || [
                                "mvnw",
                                "mvnw.cmd",
                                ".mvn/maven.config",
                                ".mvn/jvm.config",
                                ".mvn/extensions.xml",
                                ".mvn/wrapper/maven-wrapper.properties",
                                ".mvn/wrapper/maven-wrapper.jar",
                            ]
                            .iter()
                            .any(|file| input == &self.root.join(file)))
                }
                Tool::Gradle => {
                    crate::gradle::is_control(input)
                        && (!input.ancestors().any(|dir| dir.ends_with("buildSrc/src"))
                            || matches!(
                                input.extension().and_then(|ext| ext.to_str()),
                                Some(
                                    "java"
                                        | "kt"
                                        | "kts"
                                        | "groovy"
                                        | "gradle"
                                        | "properties"
                                        | "xml"
                                        | "toml"
                                )
                            ))
                }
            };
            ensure!(valid, UNAVAILABLE);
            let Some(reader) = file(&path)? else {
                Self::append(&mut digest, input, None);
                continue;
            };
            let size = reader.metadata()?.len();
            remaining = remaining.checked_sub(size).context(UNAVAILABLE)?;
            let mut contents = Sha256::new();
            ensure!(
                io::copy(&mut reader.take(size + 1), &mut contents)? == size,
                UNAVAILABLE
            );
            Self::append(&mut digest, input, Some(contents.finalize().into()));
        }
        Ok(format!("{:x}", digest.finalize()))
    }

    fn validate(&self, snapshot: &BuildSnapshot, inputs: &[PathBuf]) -> Result<()> {
        snapshot.validate()?;
        ensure!(
            snapshot
                .modules
                .iter()
                .any(|module| module.directory == self.root),
            UNAVAILABLE
        );
        if self.tool == Tool::Gradle {
            let builds = snapshot
                .modules
                .iter()
                .filter(|module| module.id == module.build)
                .map(|module| (module.id.as_str(), module.directory.as_path()))
                .collect::<BTreeMap<_, _>>();
            let roots = builds.values().copied().collect::<BTreeSet<_>>();
            ensure!(
                inputs
                    .iter()
                    .all(|file| file.ancestors().any(|dir| roots.contains(dir))),
                UNAVAILABLE
            );
            ensure!(
                snapshot.modules.iter().all(|module| {
                    (module.id == ":") == (module.directory == self.root)
                        && builds.contains_key(module.build.as_str())
                        && (module.build == ":"
                            || module.id == module.build
                            || module
                                .id
                                .strip_prefix(&module.build)
                                .is_some_and(|suffix| suffix.starts_with(':')))
                }),
                UNAVAILABLE
            );
        }
        for module in &snapshot.modules {
            let path = self.owner.worktree.join(&module.directory);
            ensure!(
                self.owner.relative(&path)? == module.directory
                    && path.is_dir()
                    && SanitizedPath::new(&path.canonicalize()?).as_path() == path,
                UNAVAILABLE
            );
            if self.tool == Tool::Maven {
                let mut permitted = 0;
                for dependency in &module.dependencies {
                    let depth = dependency.depth.context(UNAVAILABLE)?;
                    ensure!(depth <= permitted && depth <= 48, UNAVAILABLE);
                    permitted = depth + 1;
                }
                let pom = module.directory.join("pom.xml");
                ensure!(
                    module.directory.starts_with(&self.root)
                        && inputs.binary_search(&pom).is_ok()
                        && file(&self.owner.worktree.join(pom))?.is_some(),
                    UNAVAILABLE
                );
            }
            for source in &module.sources {
                let path = self.owner.worktree.join(&source.directory);
                ensure!(self.owner.relative(&path)? == source.directory, UNAVAILABLE);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn load(&self) -> Result<Option<BuildSnapshot>> {
        self.load_if(|_, _| true)
    }

    fn load_if(
        &self,
        accept: impl FnOnce(&[PathBuf], &BuildSnapshot) -> bool,
    ) -> Result<Option<BuildSnapshot>> {
        if !cache_directory(&self.owner.directory, &self.owner.roots, false)? {
            return Ok(None);
        }
        if self
            .file
            .symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        let Some(reader) = file(&self.file)? else {
            return Ok(None);
        };
        let size = reader.metadata()?.len();
        ensure!(size <= MAX_BYTES, UNAVAILABLE);
        let mut bytes = Vec::with_capacity(size as usize);
        reader.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == size, UNAVAILABLE);
        let Some((checksum, payload)) = bytes.split_at_checked(HEADER) else {
            anyhow::bail!(UNAVAILABLE)
        };
        ensure!(checksum == &Sha256::digest(payload)[..], UNAVAILABLE);
        let item: Stored = serde_json::from_slice(payload).ok().context(UNAVAILABLE)?;
        ensure!(
            item.owner == self.key && item.version == FORMAT && item.tool == self.tool,
            UNAVAILABLE
        );
        if !accept(&item.inputs, &item.snapshot) {
            return Ok(None);
        }
        self.validate(&item.snapshot, &item.inputs)?;
        Ok((self.digest(&item.inputs)? == item.digest).then_some(item.snapshot))
    }
}

pub(crate) struct Publication {
    store: Store,
    temp: NamedTempFile,
}

struct LimitedBuffer(Vec<u8>);

impl io::Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES as usize - HEADER - self.0.len() {
            return Err(io::Error::other(UNAVAILABLE));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Proof {
    pub(crate) fn owner(&self) -> &Owner {
        &self.store.owner
    }

    pub(crate) fn stage(self, snapshot: BuildSnapshot) -> Result<Publication> {
        self.store.validate(&snapshot, &self.inputs)?;
        ensure!(self.store.digest(&self.inputs)? == self.digest, UNAVAILABLE);
        let item = Stored {
            version: FORMAT,
            owner: self.store.key.clone(),
            tool: self.store.tool,
            inputs: self.inputs,
            digest: self.digest,
            snapshot,
        };
        let mut bytes = LimitedBuffer(Vec::new());
        serde_json::to_writer(&mut bytes, &item)?;
        cache_directory(&self.store.owner.directory, &self.store.owner.roots, true)?;
        let mut temp = NamedTempFile::new_in(&self.store.owner.directory)?;
        temp.write_all(&Sha256::digest(&bytes.0))?;
        temp.write_all(&bytes.0)?;
        temp.flush()?;
        Ok(Publication {
            store: self.store,
            temp,
        })
    }
}

impl Publication {
    pub(crate) fn commit(self, project: &Project, cx: &App) {
        if self.store.owner.current(project, cx) {
            cx.background_spawn(async move {
                optional(self.publish());
            })
            .detach();
        }
    }

    fn publish(self) -> Result<()> {
        // Separate windows can finish imports of the same build out of order.
        static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _guard = WRITER.lock();
        let base = &self.store.owner.directory;
        ensure!(
            cache_directory(base, &self.store.owner.roots, false)?,
            UNAVAILABLE
        );
        if let Some(previous) = file(&self.store.file)? {
            ensure!(
                previous.metadata()?.modified()? < self.temp.as_file().metadata()?.modified()?,
                UNAVAILABLE
            );
        }
        self.temp
            .persist(&self.store.file)
            .map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
