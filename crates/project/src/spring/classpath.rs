use crate::{
    java_project::{JavaLibrary, JavaModule, JavaProjectKind, JavaProjectSnapshot, JavaRootKind},
    java_runtime::inspect_jdk,
};
use aho_corasick::AhoCorasick;
use anyhow::{Context as _, Result, ensure};
use async_zip::base::read::seek::ZipFileReader;
use futures::io::{AsyncReadExt as _, AsyncSeekExt as _, BufReader};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    io::{ErrorKind, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use url::Url;
use util::paths::SanitizedPath;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpringClasspathIssue {
    UnknownProjectName,
    UnresolvedDependency,
    UnresolvedEntry,
    UnsafePath,
    UnknownSourceKind,
    MissingOutput,
    MissingLibrary,
    UnreadableLibrary,
    ScanLimit,
    UnknownBootVersion,
    ConflictingBootVersions,
    UnknownFrameworkVersion,
    ConflictingFrameworkVersions,
    UnknownRuntime,
}

type Issues = BTreeSet<SpringClasspathIssue>;
type Modules = BTreeMap<String, SpringModule>;
type Scan = (Modules, BTreeMap<PathBuf, Issues>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpringModule {
    pub uri: String,
    pub name: String,
    pub directory: PathBuf,
    pub boot: bool,
    pub boot_version: Option<String>,
    pub framework: bool,
    pub framework_version: Option<String>,
    pub issues: Issues,
    classpath: Arc<Classpath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Classpath {
    entries: Vec<Value>,
    jre: Value,
    build: Value,
    options: Value,
    libraries: Vec<Stamp>,
    extensions: BTreeSet<(&'static str, Option<String>)>,
}

impl SpringModule {
    #[cfg(test)]
    pub(super) fn for_navigation_test(directory: PathBuf, source: PathBuf) -> Self {
        Self {
            name: "application".into(),
            uri: Url::from_directory_path(&directory)
                .expect("module URI")
                .into(),
            directory,
            boot: true,
            boot_version: None,
            framework: true,
            framework_version: None,
            issues: Issues::default(),
            classpath: Arc::new(Classpath {
                entries: vec![json!({"kind":"source", "path":source, "isOwn":true})],
                jre: Value::Null,
                build: Value::Null,
                options: json!({}),
                libraries: Vec::new(),
                extensions: BTreeSet::new(),
            }),
        }
    }

    pub(super) fn framework_extensions(&self) -> &BTreeSet<(&'static str, Option<String>)> {
        &self.classpath.extensions
    }

    pub(super) fn owns_source_root(&self, root: &Path) -> bool {
        self.classpath.entries.iter().any(|entry| {
            entry["kind"] == "source"
                && entry["isOwn"] == true
                && entry["path"]
                    .as_str()
                    .is_some_and(|source| root == Path::new(source))
        })
    }

    pub(super) fn has_source(&self, path: &Path) -> bool {
        self.classpath.entries.iter().any(|entry| {
            entry["kind"] == "source"
                && entry["isOwn"] == true
                && entry["path"]
                    .as_str()
                    .is_some_and(|source| path.starts_with(source))
        })
    }

    pub(super) fn event(&self, deleted: bool) -> Value {
        if deleted {
            return json!([self.uri, self.name, true, {"entries": [], "jre": null}, null, {}]);
        }
        json!([
            self.uri, self.name, false,
            {"entries": self.classpath.entries, "jre": self.classpath.jre},
            self.classpath.build, self.classpath.options
        ])
    }

    fn needs_removal(&self, next: &Self) -> bool {
        // JdtLsProjectCache compares just the name, an unordered set of CPEs and
        // ProjectBuild. Replacing the project is required for VM/option changes,
        // reordered classpaths and binaries replaced at an unchanged path.
        self.name != next.name
            || (self.classpath != next.classpath
                && self.classpath.build == next.classpath.build
                && self.classpath.entries.iter().collect::<HashSet<_>>()
                    == next.classpath.entries.iter().collect::<HashSet<_>>())
    }
}

pub(super) fn changes(previous: &Modules, current: &Modules) -> Vec<Value> {
    let removed = previous.iter().filter_map(|(uri, module)| {
        current
            .get(uri)
            .is_none_or(|next| module.needs_removal(next))
            .then(|| module.event(true))
    });
    let updated = current.iter().filter_map(|(uri, module)| {
        previous
            .get(uri)
            .is_none_or(|old| old.name != module.name || old.classpath != module.classpath)
            .then(|| module.event(false))
    });
    removed.chain(updated).collect()
}

#[derive(Default, Clone)]
struct Evidence {
    // An empty set means no class was found. None means a class was found but
    // its archive didn't identify its version (e.g. a shaded application JAR).
    boot: BTreeSet<Option<String>>,
    framework: BTreeSet<Option<String>>,
    extensions: BTreeSet<(&'static str, Option<String>)>,
}

fn version(
    evidence: &BTreeSet<Option<String>>,
    issues: &mut Issues,
    unknown: SpringClasspathIssue,
    conflict: SpringClasspathIssue,
) -> Option<String> {
    if evidence.contains(&None) {
        issues.insert(unknown);
    }
    if evidence.iter().flatten().count() > 1 {
        issues.insert(conflict);
    }
    if evidence.len() == 1 {
        evidence.first().cloned().flatten()
    } else {
        None
    }
}

pub(super) struct Artifact {
    pub group: &'static str,
    pub name: &'static str,
    pub marker: &'static str,
}

fn markers() -> impl Iterator<Item = &'static Artifact> {
    ARTIFACTS.iter().chain(super::microservices::ARTIFACTS)
}

const ARTIFACTS: &[Artifact] = &[
    Artifact {
        group: "org.springframework.boot",
        name: "spring-boot",
        marker: "org/springframework/boot/SpringApplication.class",
    },
    Artifact {
        group: "org.springframework",
        name: "spring-core",
        marker: "org/springframework/core/SpringVersion.class",
    },
    Artifact {
        group: "org.springframework",
        name: "spring-context",
        marker: "org/springframework/context/ApplicationContext.class",
    },
];

fn valid_version(value: &str) -> bool {
    value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-+_".contains(&byte))
        && value.split_once('.').is_some_and(|(major, rest)| {
            !major.is_empty()
                && major.bytes().all(|byte| byte.is_ascii_digit())
                && rest.starts_with(|character: char| character.is_ascii_digit())
        })
}

fn metadata_versions(manifest: &str, properties: &str, artifact: &Artifact) -> BTreeSet<String> {
    let mut versions = BTreeSet::new();
    let manifest = manifest.replace("\r\n ", "").replace("\n ", "");
    let header = |key: &str| {
        manifest
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim())
    };
    let title = header("Implementation-Title");
    let module = header("Automatic-Module-Name");
    if (title.is_some() || module.is_some())
        && title.is_none_or(|title| title.replace(' ', "-").eq_ignore_ascii_case(artifact.name))
        && module.is_none_or(|module| module.replace('.', "-") == artifact.name)
        && let Some(version) = header("Implementation-Version").filter(|value| valid_version(value))
    {
        versions.insert(version.to_owned());
    }
    let property = |key: &str| {
        properties
            .lines()
            .filter_map(|line| line.split_once(['=', ':']))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim())
    };
    if property("groupId") == Some(artifact.group)
        && property("artifactId") == Some(artifact.name)
        && let Some(version) = property("version").filter(|value| valid_version(value))
    {
        versions.insert(version.to_owned());
    }
    versions
}

type Jar = ZipFileReader<BufReader<smol::fs::File>>;

async fn contents(jar: &mut Jar, name: &str) -> Result<Vec<u8>> {
    bounded_contents(jar, name, 128 * 1024).await
}

async fn bounded_contents(jar: &mut Jar, name: &str, limit: u64) -> Result<Vec<u8>> {
    let mut matches = jar
        .file()
        .entries()
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.filename().as_str().ok() == Some(name));
    let Some((index, entry)) = matches.next() else {
        return Ok(Vec::new());
    };
    let size = entry.uncompressed_size();
    let checksum = entry.crc32();
    ensure!(
        matches.next().is_none() && size <= limit && entry.compressed_size() <= limit,
        "Duplicate or oversized JAR entry"
    );
    let mut reader = jar.reader_without_entry(index).await?;
    let mut bytes = Vec::new();
    (&mut reader)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 == size && checksum == reader.compute_hash(),
        "Invalid JAR entry"
    );
    Ok(bytes)
}

async fn jar_directory(
    path: &Path,
    stamp: Stamp,
    budget: &mut usize,
) -> Result<(smol::fs::File, Vec<u8>)> {
    // async_zip allocates from the declared entry count before decoding any
    // entries. Accept ordinary, single-disk JARs only and bound the index first.
    let mut file = smol::fs::File::open(path).await?;
    let mut footer = [0u8; 42];
    file.seek(SeekFrom::End(-42)).await?;
    file.read_exact(&mut footer).await?;
    let count = u16::from_le_bytes([footer[30], footer[31]]);
    let size = u32::from_le_bytes(footer[32..36].try_into()?);
    let offset = u32::from_le_bytes(footer[36..40].try_into()?);
    ensure!(
        !footer.starts_with(b"PK\x06\x07")
            && footer[20..].starts_with(b"PK\x05\x06\0\0\0\0")
            && !footer[24..].windows(4).any(|part| part == b"PK\x05\x06")
            && footer.ends_with(&[0, 0])
            && footer[28..30] == footer[30..32]
            && count <= 32_768
            && u32::from(count) * 46 <= size
            && size <= 4 * 1024 * 1024
            && u64::from(offset) + u64::from(size) + 22 == stamp.size,
        "Unsupported JAR directory"
    );
    *budget = budget
        .checked_sub(size as usize)
        .context("JAR directory scan limit")?;
    let mut directory = vec![0; size as usize];
    file.seek(SeekFrom::Start(offset.into())).await?;
    file.read_exact(&mut directory).await?;
    Ok((file, directory))
}

impl SpringModule {
    pub(super) fn production_resource_roots(&self) -> impl Iterator<Item = &Path> {
        self.classpath.entries.iter().filter_map(|entry| {
            (entry["kind"] == "source"
                && entry["isTest"] == false
                && entry["isJavaContent"] == false)
                .then(|| entry["path"].as_str().map(Path::new))
                .flatten()
        })
    }

    pub(super) fn metadata_archives(&self) -> impl Iterator<Item = (&Path, Stamp)> {
        self.classpath
            .entries
            .iter()
            .filter(|entry| entry["kind"] == "binary" && entry["isSystem"] != true)
            .zip(self.classpath.libraries.iter().copied())
            .filter_map(|(entry, stamp)| {
                let path = Path::new(entry["path"].as_str()?);
                (entry["isTest"] != true && path.extension()?.eq_ignore_ascii_case("jar"))
                    .then_some((path, stamp))
            })
    }
}

pub(super) async fn configuration_metadata(
    path: &Path,
    stamp: Stamp,
    budget: &mut usize,
) -> Result<Vec<Vec<u8>>> {
    const NAMES: [&str; 2] = [
        "META-INF/spring-configuration-metadata.json",
        "META-INF/additional-spring-configuration-metadata.json",
    ];
    let metadata = path.symlink_metadata()?;
    ensure!(
        canonical(path).as_deref() == Some(path)
            && metadata.is_file()
            && metadata.len() == stamp.size
            && metadata.modified()? == stamp.modified
            && stamp.size <= 128 * 1024 * 1024,
        "Spring library changed"
    );
    let (file, directory) = jar_directory(path, stamp, budget).await?;
    if !directory
        .windows("spring-configuration-metadata.json".len())
        .any(|part| part == b"spring-configuration-metadata.json")
    {
        return Ok(Vec::new());
    }
    let mut jar = Jar::new(BufReader::new(file)).await?;
    let mut found = Vec::new();
    for name in NAMES {
        let bytes = bounded_contents(&mut jar, name, 4 * 1024 * 1024).await?;
        if !bytes.is_empty() {
            found.push(bytes);
        }
    }
    Ok(found)
}

async fn read_jar(
    path: &Path,
    stamp: Stamp,
    matcher: &AhoCorasick,
    budget: &mut usize,
) -> Result<Evidence> {
    let (file, directory) = jar_directory(path, stamp, budget).await?;
    let mut evidence = Evidence::default();
    if !matcher.is_match(&directory) {
        return Ok(evidence);
    }
    let mut jar = Jar::new(BufReader::new(file)).await?;
    let manifest = contents(&mut jar, "META-INF/MANIFEST.MF").await?;
    for artifact in markers() {
        let class = contents(&mut jar, artifact.marker).await?;
        if !class.starts_with(b"\xca\xfe\xba\xbe") {
            continue;
        }
        let pom = format!(
            "META-INF/maven/{}/{}/pom.properties",
            artifact.group, artifact.name
        );
        let properties = contents(&mut jar, &pom).await?;
        let versions = metadata_versions(
            &String::from_utf8_lossy(&manifest),
            &String::from_utf8_lossy(&properties),
            artifact,
        );
        if artifact.group != "org.springframework" && artifact.group != "org.springframework.boot" {
            if versions.is_empty() {
                evidence.extensions.insert((artifact.name, None));
            } else {
                evidence
                    .extensions
                    .extend(versions.into_iter().map(|v| (artifact.name, Some(v))));
            }
            continue;
        }
        let target = if artifact.name == "spring-boot" {
            &mut evidence.boot
        } else {
            &mut evidence.framework
        };
        if versions.is_empty() {
            target.insert(None);
        } else {
            target.extend(versions.into_iter().map(Some));
        }
    }
    Ok(evidence)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    size: u64,
    modified: SystemTime,
}

#[derive(Default)]
struct Library {
    binary: Option<(PathBuf, Stamp)>,
    evidence: Evidence,
    issue: Option<SpringClasspathIssue>,
}

fn local(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && path.to_str().is_some_and(|path| {
            !path.starts_with("//")
                && !path.starts_with("\\\\")
                && !path.chars().any(char::is_control)
        })
}

struct Worktree<'a> {
    root: &'a Path,
    canonical: PathBuf,
    other_roots: Vec<PathBuf>,
}

fn canonical(path: &Path) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    let resolved = SanitizedPath::new(&resolved).as_path();
    local(resolved).then(|| resolved.to_owned())
}

// Output and generated source folders may not exist yet. A dangling
// symlink is not a missing folder and must not inherit the parent's trust.
fn resolved_path(path: &Path) -> Option<PathBuf> {
    for parent in path.ancestors() {
        match parent.symlink_metadata() {
            Ok(_) => {
                let mut resolved = canonical(parent)?;
                if parent != path {
                    resolved.push(path.strip_prefix(parent).ok()?);
                }
                return Some(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

impl Worktree<'_> {
    fn allowed(&self, path: &Path, root: &Path, recursive: bool) -> bool {
        // Project identity can be an ancestor of another worktree, but never
        // register a searchable directory that would include that worktree.
        path.starts_with(root)
            && self.other_roots.iter().all(|other| {
                (root != other && root.starts_with(other))
                    || (!path.starts_with(other) && (!recursive || !other.starts_with(path)))
            })
    }

    fn contains(&self, path: &Path, recursive: bool) -> bool {
        local(path)
            && self.allowed(path, self.root, recursive)
            && resolved_path(path)
                .is_some_and(|resolved| self.allowed(&resolved, &self.canonical, recursive))
    }

    fn external(&self, path: &Path) -> bool {
        local(path)
            && !path.starts_with(self.root)
            && !path.starts_with(&self.canonical)
            && !self.other_roots.iter().any(|root| path.starts_with(root))
    }
}

fn test_scope(test: bool, scope: Option<&str>) -> bool {
    test || scope == Some("test")
}

fn is_test(library: &JavaLibrary) -> bool {
    test_scope(library.test, library.scope.as_deref())
}

fn checked_binary(
    worktree: &Worktree,
    path: &Path,
) -> Result<(PathBuf, Stamp), SpringClasspathIssue> {
    let external = !path.starts_with(worktree.root);
    if !local(path)
        || (external && !worktree.external(path))
        || (!external && !worktree.allowed(path, worktree.root, true))
    {
        return Err(SpringClasspathIssue::UnsafePath);
    }
    let metadata = path
        .symlink_metadata()
        .map_err(|_| SpringClasspathIssue::MissingLibrary)?;
    let resolved = canonical(path).ok_or(SpringClasspathIssue::UnsafePath)?;
    if external && (!metadata.is_file() || !worktree.external(&resolved))
        || !external && !worktree.allowed(&resolved, &worktree.canonical, true)
    {
        return Err(SpringClasspathIssue::UnsafePath);
    }
    // Use the checked target for scanning, cache lookup and publication. A
    // dependency cache itself may be mounted through a directory alias.
    let metadata = resolved
        .symlink_metadata()
        .map_err(|_| SpringClasspathIssue::MissingLibrary)?;
    let archive = metadata.is_file()
        && resolved.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("jar") || extension.eq_ignore_ascii_case("zip")
        });
    if !archive && (external || !metadata.is_dir()) {
        return Err(SpringClasspathIssue::UnsafePath);
    }
    let stamp = Stamp {
        size: metadata.len(),
        modified: metadata
            .modified()
            .map_err(|_| SpringClasspathIssue::UnreadableLibrary)?,
    };
    Ok((resolved, stamp))
}

async fn libraries<'a>(
    worktree: &Worktree<'_>,
    modules: &[&'a JavaModule],
) -> BTreeMap<&'a Path, Library> {
    // Shared Maven/Gradle dependencies are read once, including negative hits.
    // Revalidate the file before every reuse. Never cache workspace membership.
    static CACHE: Mutex<BTreeMap<PathBuf, (Stamp, Evidence)>> = Mutex::new(BTreeMap::new());
    const MAX_PROBES: usize = 512;
    let mut budget = 64 * 1024 * 1024;
    let mut candidates = BTreeMap::<&Path, bool>::new();
    for library in modules.iter().flat_map(|module| &module.libraries) {
        *candidates.entry(&library.binary).or_default() |= !is_test(library);
    }
    let mut candidates = candidates.into_iter().collect::<Vec<_>>();
    // A filename may prioritize inspection on a very large classpath. It
    // cannot establish presence, identity or a version.
    if candidates.len() > MAX_PROBES {
        candidates.sort_by_key(|(path, _)| {
            !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| markers().any(|artifact| name.starts_with(artifact.name)))
        });
    }
    let matcher = AhoCorasick::new(markers().map(|artifact| artifact.marker));
    let mut checked = BTreeMap::<&Path, Library>::new();
    let mut probes = 0;
    for (path, production) in candidates {
        let library = checked.entry(path).or_default();
        let (path, stamp) = match checked_binary(worktree, path) {
            Ok(binary) => binary,
            Err(issue) => {
                library.issue = Some(issue);
                continue;
            }
        };
        let path = library.binary.insert((path, stamp)).0.as_path();
        if !production || path.is_dir() {
            continue;
        }
        if let Some((_, found)) = CACHE.lock().get(path).filter(|(last, _)| *last == stamp) {
            library.evidence = found.clone();
            continue;
        }
        if probes == MAX_PROBES || budget == 0 || stamp.size > 128 * 1024 * 1024 {
            library.issue = Some(SpringClasspathIssue::ScanLimit);
            continue;
        }
        let Ok(matcher) = &matcher else {
            library.issue = Some(SpringClasspathIssue::UnreadableLibrary);
            continue;
        };
        probes += 1;
        match read_jar(path, stamp, matcher, &mut budget).await {
            Ok(found) => {
                let mut cache = CACHE.lock();
                if cache.len() >= 4096 {
                    cache.clear();
                }
                cache.insert(path.to_owned(), (stamp, found.clone()));
                library.evidence = found;
            }
            Err(_) => library.issue = Some(SpringClasspathIssue::UnreadableLibrary),
        }
    }
    checked
}

type Projects<'a> = BTreeMap<&'a str, Option<&'a JavaModule>>;

fn source_entries<'a>(
    module: &'a JavaModule,
    projects: &Projects<'a>,
    worktree: &Worktree<'_>,
    issues: &mut Issues,
) -> Vec<Value> {
    let mut entries = IndexMap::new();
    let mut visited = BTreeSet::new();
    let mut pending = VecDeque::from([(module, false, true)]);
    while let Some((owner, test_only, include_tests)) = pending.pop_front() {
        // Different edges to the same module can grant different source sets.
        // Keep their union while bounding cycles to four states per project.
        if !visited.insert((&owner.directory, test_only, include_tests)) {
            continue;
        }
        if owner.unresolved_entries > 0 {
            issues.insert(SpringClasspathIssue::UnresolvedEntry);
        }
        for root in &owner.roots {
            if root.test && !include_tests {
                continue;
            }
            // Spring Tools constructs new File(outputFolder) unconditionally.
            let Some(output) = root.output.as_ref().or(owner.output.as_ref()) else {
                issues.insert(SpringClasspathIssue::MissingOutput);
                continue;
            };
            if !worktree.contains(&root.path, true) || !worktree.contains(output, true) {
                issues.insert(SpringClasspathIssue::UnsafePath);
                continue;
            }
            if root.kind == JavaRootKind::Unknown {
                issues.insert(SpringClasspathIssue::UnknownSourceKind);
            }
            let key = (&owner.directory, &root.path);
            let test = test_only || root.test;
            if test && entries.contains_key(&key) {
                continue;
            }
            entries.insert(
                key,
                json!({
                    "kind": "source", "path": root.path, "outputFolder": output,
                    "isOwn": owner.directory == module.directory, "isTest": test,
                    "isJavaContent": root.kind == JavaRootKind::Source,
                    "extra": {"project": owner.directory, "projectName": owner.name}
                }),
            );
        }
        for reference in &owner.dependencies {
            let test = test_scope(reference.test, reference.scope.as_deref());
            if test && !include_tests {
                continue;
            }
            let Some(Some(target)) = projects.get(reference.project.as_str()) else {
                issues.insert(SpringClasspathIssue::UnresolvedDependency);
                continue;
            };
            pending.push_back((
                target,
                test_only || test,
                include_tests && !reference.without_test_code,
            ));
        }
    }
    entries.into_values().collect()
}

fn build(module: &JavaModule, worktree: &Worktree) -> Value {
    let (kind, candidates): (_, &[&str]) = match module.kind {
        JavaProjectKind::Maven => ("maven", &["pom.xml"]),
        JavaProjectKind::Gradle => ("gradle", &["build.gradle", "build.gradle.kts"]),
        _ => return Value::Null,
    };
    let file = candidates
        .iter()
        .map(|name| module.directory.join(name))
        .find(|path| worktree.contains(path, false) && path.is_file())
        .and_then(|path| Url::from_file_path(path).ok());
    json!({"type": kind, "buildFile": file.as_ref().map(Url::as_str), "tasks": []})
}

fn project(
    module: &JavaModule,
    projects: &Projects<'_>,
    worktree: &Worktree,
    default_sdk: Option<&Path>,
    libraries: &BTreeMap<&Path, Library>,
    issues: &mut Issues,
) -> Option<SpringModule> {
    let Some(name) = module
        .name
        .as_ref()
        .filter(|name| projects.get(name.as_str()).is_some_and(Option::is_some))
    else {
        issues.insert(SpringClasspathIssue::UnknownProjectName);
        return None;
    };
    if module.unresolved_entries > 0 {
        issues.insert(SpringClasspathIssue::UnresolvedEntry);
    }
    if module.dependencies.iter().any(|dependency| {
        !projects
            .get(dependency.project.as_str())
            .is_some_and(Option::is_some)
    }) {
        issues.insert(SpringClasspathIssue::UnresolvedDependency);
    }
    // JDT resolves the binary classpath in each consumer's own dependency
    // management context. Copying a peer's libraries can undo its exclusions.
    let mut evidence = Evidence::default();
    let mut binaries = IndexMap::new();
    for library in &module.libraries {
        let checked = libraries.get(library.binary.as_path())?;
        if let Some(issue) = checked.issue {
            issues.insert(issue);
        }
        let Some((binary, stamp)) = &checked.binary else {
            continue;
        };
        if !is_test(library) {
            evidence.boot.extend(checked.evidence.boot.iter().cloned());
            evidence
                .extensions
                .extend(checked.evidence.extensions.iter().cloned());
            evidence
                .framework
                .extend(checked.evidence.framework.iter().cloned());
        } else if binaries.contains_key(binary) {
            continue;
        }
        binaries.insert(binary, (library, *stamp));
    }
    if evidence.boot.is_empty() && evidence.framework.is_empty() {
        return None;
    }
    let uri = Url::from_file_path(&module.directory).ok()?;
    let mut entries = source_entries(module, projects, worktree, issues);
    let mut stamps = Vec::with_capacity(binaries.len());
    for (path, (library, stamp)) in binaries {
        stamps.push(stamp);
        let mut entry = json!({"kind": "binary", "path": path, "isTest": is_test(library)});
        if let Some(scope) = &library.scope {
            entry["extra"] = json!({"scope": scope});
        }
        if let Some(source) = &library.sources
            && worktree.contains(source, true)
            && let Ok(url) = Url::from_file_path(source)
        {
            entry["sourceContainerUrl"] = json!(url.as_str());
        }
        entries.push(entry);
    }
    let compiler = &module.compiler;
    let mut options = json!({});
    for (key, value) in [
        ("org.eclipse.jdt.core.compiler.source", &compiler.source),
        (
            "org.eclipse.jdt.core.compiler.compliance",
            &compiler.compliance,
        ),
        (
            "org.eclipse.jdt.core.compiler.codegen.targetPlatform",
            &compiler.target,
        ),
    ] {
        if let Some(value) = value {
            options[key] = json!(value);
        }
    }
    let home = compiler
        .vm_location
        .as_deref()
        .or(default_sdk)
        .filter(|path| worktree.external(path));
    let installation = home
        .and_then(|path| {
            let mut excluded = worktree.other_roots.clone();
            excluded.push(worktree.canonical.clone());
            inspect_jdk(path, &excluded).ok()
        })
        .filter(|jdk| worktree.external(&jdk.home));
    if let Some(jdk) = &installation {
        let system = jdk.home.join(if jdk.major == 8 {
            "jre/lib/rt.jar"
        } else {
            "lib/jrt-fs.jar"
        });
        if let Some(system) = canonical(&system)
            && system.starts_with(&jdk.home)
            && worktree.external(&system)
            && system.is_file()
        {
            entries.push(json!({"kind":"binary", "path": system, "isSystem": true}));
        } else {
            issues.insert(SpringClasspathIssue::UnknownRuntime);
        }
    } else {
        issues.insert(SpringClasspathIssue::UnknownRuntime);
    }
    let jre = installation
        .map(|jdk| json!({"version": jdk.version, "installationPath": jdk.home}))
        .unwrap_or(Value::Null);
    Some(SpringModule {
        uri: uri.to_string(),
        name: name.clone(),
        directory: module.directory.clone(),
        boot: !evidence.boot.is_empty(),
        boot_version: version(
            &evidence.boot,
            issues,
            SpringClasspathIssue::UnknownBootVersion,
            SpringClasspathIssue::ConflictingBootVersions,
        ),
        framework: !evidence.framework.is_empty(),
        framework_version: version(
            &evidence.framework,
            issues,
            SpringClasspathIssue::UnknownFrameworkVersion,
            SpringClasspathIssue::ConflictingFrameworkVersions,
        ),
        issues: issues.clone(),
        classpath: Arc::new(Classpath {
            entries,
            jre,
            build: build(module, worktree),
            options,
            libraries: stamps,
            extensions: evidence.extensions,
        }),
    })
}

pub(crate) fn validate_boot_paths<'a>(
    root: &Path,
    roots: &[PathBuf],
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<()> {
    let mut other_roots = Vec::new();
    for other in roots.iter().filter(|path| path.as_path() != root) {
        other_roots.push(other.clone());
        other_roots.push(resolved_path(other).context("Invalid Java worktree")?);
    }
    let worktree = Worktree {
        root,
        canonical: canonical(root).context("Invalid application root")?,
        other_roots,
    };
    for path in paths {
        let accepted = if path.starts_with(root) {
            worktree.contains(path, true)
        } else {
            worktree.external(path)
                && resolved_path(path).is_some_and(|resolved| {
                    worktree.external(&resolved)
                        && worktree
                            .other_roots
                            .iter()
                            .all(|other| !other.starts_with(&resolved))
                        && !worktree.canonical.starts_with(&resolved)
                })
        };
        ensure!(
            accepted,
            "Spring Boot classpath crosses a worktree boundary"
        );
    }
    Ok(())
}

async fn scan_modules(
    root: &Path,
    default_sdk: Option<&Path>,
    modules: &[&JavaModule],
    other_roots: &[PathBuf],
) -> Scan {
    let mut result = Modules::new();
    let mut failures = BTreeMap::new();
    let Some(canonical) = canonical(root) else {
        failures.insert(
            root.to_owned(),
            Issues::from([SpringClasspathIssue::UnsafePath]),
        );
        return (result, failures);
    };
    let mut boundaries = other_roots.to_vec();
    for other in other_roots {
        if let Some(resolved) = resolved_path(other)
            && resolved != *other
        {
            boundaries.push(resolved);
        }
    }
    let worktree = Worktree {
        root,
        canonical,
        other_roots: boundaries,
    };
    let mut projects = Projects::new();
    let mut accepted = Vec::new();
    for &module in modules {
        if module.kind == JavaProjectKind::Container {
            continue;
        }
        let accepted_path =
            worktree.contains(&module.directory, false) && module.directory.is_dir();
        if let Some(name) = module.name.as_deref().filter(|name| !name.is_empty()) {
            projects
                .entry(name)
                .and_modify(|value| *value = None)
                .or_insert(accepted_path.then_some(module));
        }
        if !accepted_path {
            failures.insert(
                module.directory.clone(),
                Issues::from([SpringClasspathIssue::UnsafePath]),
            );
            continue;
        }
        accepted.push(module);
    }
    let libraries = libraries(&worktree, &accepted).await;
    for module in accepted {
        let mut issues = Issues::new();
        if let Some(project) = project(
            module,
            &projects,
            &worktree,
            default_sdk,
            &libraries,
            &mut issues,
        ) {
            result.insert(project.uri.clone(), project);
        }
        if !issues.is_empty() {
            failures.insert(module.directory.clone(), issues);
        }
    }
    (result, failures)
}

/// Run on the background executor. Both maps belong to this snapshot only.
pub(super) async fn scan(snapshot: &JavaProjectSnapshot, other_roots: &[PathBuf]) -> Scan {
    scan_modules(
        &snapshot.root,
        snapshot.default_sdk.as_deref(),
        &snapshot.modules().collect::<Vec<_>>(),
        other_roots,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_project::{
        JavaCompilerSettings, JavaModuleReference, JavaOrigin, JavaSourceRoot,
    };
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use std::fs;

    #[test]
    fn boot_classpath_excludes_other_trees_and_linked_libraries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("worktree");
        let nested = root.join("nested");
        let sibling = base.join("second");
        let cache = base.join("cache/library.jar");
        fs::create_dir_all(&nested)?;
        fs::create_dir(&sibling)?;
        let roots = [root.clone(), nested.clone(), sibling.clone()];
        validate_boot_paths(
            &root,
            &roots,
            [&root.join("target/classes"), &cache].into_iter(),
        )?;
        assert!(validate_boot_paths(&root, &roots, [&nested.join("classes")].into_iter()).is_err());
        assert!(validate_boot_paths(&root, &roots, [&sibling.join("jar")].into_iter()).is_err());
        #[cfg(unix)]
        {
            let link = base.join("alias");
            std::os::unix::fs::symlink(&sibling, &link)?;
            assert!(
                validate_boot_paths(&root, &roots, [&link.join("library.jar")].into_iter())
                    .is_err()
            );
        }
        Ok(())
    }

    const BOOT: &str = "org/springframework/boot/SpringApplication.class";
    const CORE: &str = "org/springframework/core/SpringVersion.class";
    const MANIFEST: &str = "META-INF/MANIFEST.MF";
    const CLASS: &[u8] = b"\xca\xfe\xba\xbe\x00\x00\x00\x34";

    async fn archive(path: &Path, files: &[(&str, &[u8])]) -> Result<JavaLibrary> {
        let mut jar = ZipFileWriter::new(Vec::new());
        for &(name, bytes) in files {
            jar.write_entry_whole(
                ZipEntryBuilder::new(name.into(), Compression::Deflate),
                bytes,
            )
            .await?;
        }
        fs::write(path, jar.close().await?)?;
        Ok(JavaLibrary {
            binary: path.to_owned(),
            sources: None,
            scope: Some("compile".into()),
            test: false,
        })
    }

    fn module(root: &Path, name: &str) -> Result<JavaModule> {
        let directory = root.join(format!("folder {name}"));
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("pom.xml"), "")?;
        Ok(maven_module(directory, root.join("jdk"), name))
    }

    fn maven_module(directory: PathBuf, home: PathBuf, name: &str) -> JavaModule {
        let roots = [
            ("src/main/java", JavaRootKind::Source, false),
            ("src/main/resources", JavaRootKind::Resource, false),
            ("src/test/java", JavaRootKind::Source, true),
        ]
        .map(|(path, kind, test)| JavaSourceRoot {
            path: directory.join(path),
            kind,
            test,
            kind_origin: JavaOrigin::Jdt,
            generated: None,
            source_set: None,
            output: test.then(|| directory.join("target/test-classes")),
        });
        JavaModule {
            name: Some(name.to_owned()),
            kind: JavaProjectKind::Maven,
            roots: roots.into(),
            output: Some(directory.join("target/classes")),
            directory,
            dependencies: vec![],
            libraries: vec![],
            unresolved_entries: 0,
            compiler: JavaCompilerSettings {
                source: Some("1.8".into()),
                compliance: Some("1.8".into()),
                target: Some("1.8".into()),
                vm_location: Some(home),
            },
        }
    }

    fn reference(name: &str, test: bool, without_test_code: bool) -> JavaModuleReference {
        JavaModuleReference {
            project: name.to_owned(),
            scope: None,
            test,
            without_test_code,
        }
    }

    #[test]
    fn boundaries_reject_foreign_and_nested_roots_before_reusing_cached_libraries() -> Result<()> {
        smol::block_on(async {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("project");
            let mut app = module(&root, "consumer")?;
            let foreign = temp.path().join("other");
            let nested = app.directory.join("src/main/java/nested");
            let maven = temp.path().join(".m2/repository");
            let gradle = temp.path().join(".gradle/caches");
            for directory in [&foreign, &nested, &maven, &gradle] {
                fs::create_dir_all(directory)?;
            }
            let mut good = archive(&maven.join("core.jar"), &[(CORE, CLASS)]).await?;
            good.sources = Some(nested.join("sources.jar"));
            app.roots.last_mut().context("test root")?.output = Some(nested.join("bin"));
            app.libraries = vec![
                good,
                archive(&gradle.join("utils.jar"), &[("Other.class", CLASS)]).await?,
                archive(&foreign.join("boot.jar"), &[(BOOT, CLASS)]).await?,
                archive(&nested.join("boot.jar"), &[(BOOT, CLASS)]).await?,
            ];
            let (first, _) = scan_modules(&root, None, &[&app], &[]).await;
            assert!(first.values().next().context("first import")?.boot);
            let (next, _) = scan_modules(&root, None, &[&app], &[foreign, nested]).await;
            let project = next.values().next().context("safe module")?;
            assert!(project.framework && !project.boot);
            assert!(project.issues.contains(&SpringClasspathIssue::UnsafePath));
            let event = project.event(false);
            let entries = event[3]["entries"].as_array().context("entries")?;
            for path in [maven.join("core.jar"), gradle.join("utils.jar")] {
                let path = canonical(&path).context("cache entry")?;
                assert!(entries.iter().any(|entry| entry["path"] == json!(path)));
            }
            assert!(
                !entries
                    .iter()
                    .any(|entry| entry.get("sourceContainerUrl").is_some()
                        || entry["path"] == json!(app.directory.join("src/main/java"))
                        || entry["path"] == json!(app.directory.join("src/test/java")))
            );
            Ok(())
        })
    }

    #[test]
    fn boundaries_omit_unverified_vm_and_external_jar_links() -> Result<()> {
        smol::block_on(async {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("project");
            let mut app = module(&root, "consumer")?;
            let other = temp.path().join("other");
            app.compiler.vm_location = Some(temp.path().join("missing-external-jdk"));
            fs::create_dir_all(&other)?;
            app.libraries
                .push(archive(&root.join("core.jar"), &[(CORE, CLASS)]).await?);
            #[cfg(unix)]
            {
                let mut linked = archive(&other.join("boot.jar"), &[(BOOT, CLASS)]).await?;
                let alias = temp.path().join("external.jar");
                std::os::unix::fs::symlink(&linked.binary, &alias)?;
                let linked_directory = temp.path().join("cache-alias");
                std::os::unix::fs::symlink(&other, &linked_directory)?;
                app.libraries.push(JavaLibrary {
                    binary: linked_directory.join("boot.jar"),
                    ..linked.clone()
                });
                linked.binary = alias;
                app.libraries.push(linked);
            }
            let (modules, _) = scan_modules(&root, None, &[&app], &[other]).await;
            let project = modules.values().next().context("safe module")?;
            assert!(project.event(false)[3]["jre"].is_null());
            assert!(
                project
                    .issues
                    .contains(&SpringClasspathIssue::UnknownRuntime)
            );
            assert!(!project.boot);
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires the offline Spring multi-module fixture in target/java-integration"]
    fn actual_spring_jars_and_jdk_from_offline_fixture() -> Result<()> {
        smol::block_on(async {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/java-integration")
                .canonicalize()?;
            let root = fixture.join("complete");
            let home = fixture.join("zulu/Contents/Home");
            let repository = fixture.join("repository/org/springframework");
            let dependency = |relative: &str| JavaLibrary {
                binary: repository.join(relative),
                sources: None,
                scope: Some("compile".into()),
                test: false,
            };
            let mut app = maven_module(root.join("application"), home.clone(), "application");
            app.libraries.push(dependency(
                "boot/spring-boot-starter/2.7.1/spring-boot-starter-2.7.1.jar",
            ));
            let (modules, issues) = scan_modules(&root, None, &[&app], &[]).await;
            assert!(modules.is_empty() && issues.is_empty(), "{issues:?}");
            app.libraries.extend([
                dependency("boot/spring-boot/2.7.1/spring-boot-2.7.1.jar"),
                dependency("spring-context/5.3.21/spring-context-5.3.21.jar"),
                dependency("spring-core/5.3.21/spring-core-5.3.21.jar"),
            ]);
            let (modules, issues) = scan_modules(&root, None, &[&app], &[]).await;
            assert!(issues.is_empty(), "{issues:?}");
            let app = modules.values().next().context("Spring Boot application")?;
            assert_eq!(app.boot_version.as_deref(), Some("2.7.1"));
            assert_eq!(app.framework_version.as_deref(), Some("5.3.21"));
            let event = app.event(false);
            assert_eq!(event[3]["jre"]["installationPath"], json!(home));
            assert!(
                event[3]["entries"]
                    .as_array()
                    .context("entries")?
                    .iter()
                    .any(|entry| entry["isSystem"] == true
                        && entry["path"] == json!(home.join("jre/lib/rt.jar")))
            );
            Ok(())
        })
    }

    #[test]
    fn versions_require_types_and_matching_archive_metadata() -> Result<()> {
        smol::block_on(async {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut app = module(root, "consumer")?;
            let starter = archive(
                &root.join("spring-boot-9.9.jar"),
                &[
                    (
                        MANIFEST,
                        b"Implementation-Title: Spring Boot Starter\nImplementation-Version: 9.9",
                    ),
                    ("org/springframework/boot/Other.class", CLASS),
                ],
            )
            .await?;
            let boot = archive(&root.join("binary.jar"), &[
                (MANIFEST, b"Implementation-Title: Spring Boot\r\nImplementation-Version: 3.2.1-\r\n SNAPSHOT\r\n\r\nName: other\r\nImplementation-Version: 3.0.0"),
                (BOOT, CLASS)
            ]).await?;
            let core = archive(
                &root.join("another.jar"),
                &[
                    (
                        "META-INF/maven/org.springframework/spring-core/pom.properties",
                        b"groupId=org.springframework\nartifactId=spring-core\nversion=6.1.1",
                    ),
                    (CORE, CLASS),
                ],
            )
            .await?;
            let mut tests = module(root, "only-tests")?;
            tests.libraries = vec![
                starter,
                JavaLibrary {
                    scope: Some("test".into()),
                    ..boot.clone()
                },
            ];
            app.libraries = vec![boot, core];
            let (modules, _) = scan_modules(root, None, &[&app, &tests], &[]).await;
            assert_eq!(modules.len(), 1);
            let spring = modules.values().next().context("application")?;
            assert_eq!(spring.name, "consumer");
            assert_eq!(spring.boot_version.as_deref(), Some("3.2.1-SNAPSHOT"));
            assert_eq!(spring.framework_version.as_deref(), Some("6.1.1"));

            app.libraries.push(
                archive(
                    &root.join("second.jar"),
                    &[
                        (
                            MANIFEST,
                            b"Automatic-Module-Name: spring.boot\nImplementation-Version: 2.7.18",
                        ),
                        (BOOT, CLASS),
                    ],
                )
                .await?,
            );
            let (modules, _) = scan_modules(root, None, &[&app], &[]).await;
            let spring = modules.values().next().context("conflicting versions")?;
            assert!(spring.boot && spring.boot_version.is_none());
            assert!(
                spring
                    .issues
                    .contains(&SpringClasspathIssue::ConflictingBootVersions)
            );

            app.libraries = vec![
                archive(
                    &root.join("binary.jar"),
                    &[
                        (
                            MANIFEST,
                            b"Implementation-Title: Shaded app\nImplementation-Version: 1.0",
                        ),
                        (BOOT, CLASS),
                    ],
                )
                .await?,
            ];
            let (modules, _) = scan_modules(root, None, &[&app], &[]).await;
            let spring = modules.values().next().context("unknown version")?;
            assert!(spring.boot && spring.boot_version.is_none());
            assert!(
                spring
                    .issues
                    .contains(&SpringClasspathIssue::UnknownBootVersion)
            );
            Ok(())
        })
    }

    #[test]
    fn project_events_preserve_consumer_scope_and_transitive_source_ownership() -> Result<()> {
        smol::block_on(async {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut app = module(root, "consumer")?;
            let mut middle = module(root, "middle")?;
            let mut library = module(root, "logical-name")?;
            app.dependencies.push(reference("middle", true, true));
            middle
                .dependencies
                .push(reference("logical-name", false, false));
            library
                .dependencies
                .push(reference("consumer", false, false));
            app.libraries
                .push(archive(&root.join("app.jar"), &[(BOOT, CLASS)]).await?);
            library
                .libraries
                .push(archive(&root.join("lib.jar"), &[(CORE, CLASS)]).await?);
            library.compiler.source = Some("17".into());
            library.kind = JavaProjectKind::Gradle;
            fs::write(library.directory.join("build.gradle.kts"), "")?;
            let (projects, _) = scan_modules(root, None, &[&app, &middle, &library], &[]).await;
            assert_eq!(projects.len(), 2);
            let consumer = projects
                .values()
                .find(|project| project.name == "consumer")
                .context("app")?;
            let peer = projects
                .values()
                .find(|project| project.name == "logical-name")
                .context("peer")?;
            assert!(consumer.boot && !consumer.framework);
            assert!(peer.framework && !peer.boot);
            let event = consumer.event(false);
            assert_eq!(event.as_array().context("array")?.len(), 6);
            assert_eq!(event[0], consumer.uri);
            assert!(consumer.uri.ends_with("/folder%20consumer"));
            assert_eq!(event[1], "consumer");
            assert_eq!(event[2], false);
            assert!(event[3]["jre"].is_null());
            assert!(
                consumer
                    .issues
                    .contains(&SpringClasspathIssue::UnknownRuntime)
            );
            assert_eq!(event[4]["type"], "maven");
            assert!(
                event[4]["buildFile"]
                    .as_str()
                    .context("pom URI")?
                    .ends_with("/folder%20consumer/pom.xml")
            );
            assert_eq!(event[5]["org.eclipse.jdt.core.compiler.source"], "1.8");
            assert_eq!(
                peer.event(false)[5]["org.eclipse.jdt.core.compiler.source"],
                "17"
            );
            assert_eq!(peer.event(false)[4]["type"], "gradle");
            let entries = event[3]["entries"].as_array().context("classpath")?;
            assert_eq!(entries.len(), 8);
            assert!(entries.iter().any(|entry| entry["isOwn"] == true
                && entry["outputFolder"] == json!(app.directory.join("target/test-classes"))
                && entry["isTest"] == true));
            let foreign = entries
                .iter()
                .filter(|entry| entry["extra"]["projectName"] == "logical-name")
                .collect::<Vec<_>>();
            assert_eq!(foreign.len(), 2);
            assert!(foreign.iter().all(|entry| entry["isOwn"] == false
                && entry["isTest"] == true
                && entry["outputFolder"] == json!(library.directory.join("target/classes"))));
            assert!(foreign.iter().any(|entry| entry["isJavaContent"] == false));
            assert_eq!(changes(&Modules::new(), &projects).len(), 2);
            assert!(changes(&projects, &projects).is_empty());
            app.compiler.target = Some("11".into());
            let (next, _) = scan_modules(root, None, &[&app, &middle, &library], &[]).await;
            let events = changes(&projects, &next);
            assert_eq!(events.len(), 2);
            assert_eq!(events[0], consumer.event(true));
            assert_eq!(
                events[1][5]["org.eclipse.jdt.core.compiler.codegen.targetPlatform"],
                "11"
            );
            library.output = Some(library.directory.join("changed-out"));
            let (after_rebuild, _) =
                scan_modules(root, None, &[&app, &middle, &library], &[]).await;
            let updates = changes(&next, &after_rebuild);
            assert_eq!(updates.len(), 2);
            assert!(updates.iter().all(|event| event[2] == false
                && event[3]["entries"].as_array().is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry["outputFolder"] == json!(library.output))
                })));
            assert!(
                changes(&next, &Modules::new())
                    .iter()
                    .all(|event| event[2] == true)
            );
            Ok(())
        })
    }

    #[test]
    fn unsafe_roots_bad_archives_and_unresolved_dependencies_are_reported() -> Result<()> {
        smol::block_on(async {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("project");
            let mut app = module(&root, "consumer")?;
            let foreign = module(temp.path(), "outside")?;
            app.dependencies.push(reference("outside", false, false));
            app.roots
                .push(foreign.roots.first().context("foreign source")?.clone());
            #[cfg(unix)]
            {
                let link = root.join("linked");
                std::os::unix::fs::symlink(&foreign.directory, &link)?;
                let mut source = app.roots.first().context("source")?.clone();
                source.path = link.join("not-built");
                app.roots.push(source);
            }
            app.libraries
                .push(archive(&root.join("good.jar"), &[(CORE, CLASS)]).await?);
            let bad = archive(
                &root.join("bad.jar"),
                &[(BOOT, CLASS), (MANIFEST, &vec![0; 131073])],
            )
            .await?;
            app.libraries.push(JavaLibrary {
                binary: root.join("missing.jar"),
                ..bad.clone()
            });
            app.libraries.push(bad);
            let (modules, failures) = scan_modules(&root, None, &[&app, &foreign], &[]).await;
            let issues = failures.get(&app.directory).context("issues")?;
            for issue in [
                SpringClasspathIssue::UnsafePath,
                SpringClasspathIssue::UnresolvedDependency,
                SpringClasspathIssue::MissingLibrary,
                SpringClasspathIssue::UnreadableLibrary,
            ] {
                assert!(issues.contains(&issue), "{issue:?}");
            }
            let project = modules.values().next().context("application")?;
            assert!(!project.boot);
            let event = project.event(false).to_string();
            assert!(!event.contains("outside") && !event.contains("not-built"));
            Ok(())
        })
    }
}
