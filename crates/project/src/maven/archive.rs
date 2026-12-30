use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_zip::base::read::seek::ZipFileReader;
use futures::io::{AsyncReadExt as _, BufReader, Cursor};
use quick_xml::{Reader, events::Event};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read as _, Seek as _, SeekFrom},
    path::{Component, Path, PathBuf},
};

const MAX_TEXT: u64 = 2 * 1024 * 1024;
const MAX_CLASS: u64 = 16 * 1024 * 1024;
const MAX_JAR: u64 = 128 * 1024 * 1024;
const MAX_DIRECTORY: u32 = 8 * 1024 * 1024;
const MAX_ENTRIES: u16 = 32_768;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// The resolver recorded the ID "central". A mirror may have served it.
    Central,
    Other(String),
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UsageRisk {
    ServiceLoader,
    AnnotationProcessor,
    Resources,
    Framework,
    Runtime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Package,
    Class,
    Resource,
    Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgrade {
    pub version: String,
    pub cached: bool,
    /// Names of local metadata files listing this exact version.
    pub metadata: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub jar: Option<PathBuf>,
    pub sources: Option<PathBuf>,
    pub pom: Option<PathBuf>,
    pub origins: Vec<Origin>,
    pub source_origins: Vec<Origin>,
    pub pom_origins: Vec<Origin>,
    pub upgrade: Option<Upgrade>,
    pub risks: BTreeSet<UsageRisk>,
    pub packages: Vec<String>,
    pub classes: Vec<String>,
    pub resources: Vec<String>,
    pub source_files: Vec<String>,
}

impl Artifact {
    pub fn page(&self, kind: EntryKind, query: &str, offset: usize, limit: usize) -> Vec<&str> {
        let entries = match kind {
            EntryKind::Package => &self.packages,
            EntryKind::Class => &self.classes,
            EntryKind::Resource => &self.resources,
            EntryKind::Source => &self.source_files,
        };
        let query = query.trim().to_lowercase();
        entries
            .iter()
            .map(String::as_str)
            .filter(|entry| query.is_empty() || entry.to_lowercase().contains(&query))
            .skip(offset)
            .take(limit)
            .collect()
    }

    pub fn source_for(&self, class: &str) -> Option<&str> {
        self.classes
            .binary_search_by(|name| name.as_str().cmp(class))
            .ok()?;
        let mut name = class.replace('.', "/");
        loop {
            let candidate = format!("{name}.java");
            if let Ok(index) = self.source_files.binary_search(&candidate) {
                return self.source_files.get(index).map(String::as_str);
            }
            // Nested and anonymous classes normally share their enclosing class's file.
            let (outer, inner) = name.rsplit_once('$')?;
            if inner.contains('/') {
                return None;
            }
            name.truncate(outer.len());
        }
    }

    fn index(&mut self, entry: &str) {
        if let Some(name) = entry.strip_suffix(".class")
            && name.split('/').all(|part| {
                part.chars()
                    .all(|character| character.is_alphanumeric() || matches!(character, '$' | '_'))
            })
        {
            let class = name.replace('/', ".");
            if let Some((package, _)) = class.rsplit_once('.') {
                self.packages.push(package.to_owned());
            }
            self.classes.push(class);
            return;
        }
        self.resources.push(entry.to_owned());
        if entry.starts_with("META-INF/services/") {
            self.risks.insert(UsageRisk::ServiceLoader);
        }
        match entry {
            "META-INF/services/javax.annotation.processing.Processor"
            | "META-INF/gradle/incremental.annotation.processors" => {
                self.risks.insert(UsageRisk::AnnotationProcessor);
            }
            "META-INF/beans.xml" | "META-INF/persistence.xml" | "META-INF/web-fragment.xml" => {
                self.risks.insert(UsageRisk::Framework);
            }
            _ if entry.starts_with("META-INF/spring") || entry.starts_with("BOOT-INF/") => {
                self.risks.insert(UsageRisk::Framework);
            }
            _ if entry.ends_with(".jar")
                || entry.ends_with(".dll")
                || entry.ends_with(".so")
                || entry.ends_with(".dylib")
                || entry.starts_with("META-INF/native") =>
            {
                self.risks.insert(UsageRisk::Runtime);
            }
            _ if !entry.ends_with(".class")
                && !entry.starts_with("META-INF/maven/")
                && !entry.starts_with("META-INF/services/")
                && !entry.starts_with("META-INF/LICENSE")
                && !entry.starts_with("META-INF/NOTICE")
                && entry != "META-INF/MANIFEST.MF" =>
            {
                self.risks.insert(UsageRisk::Resources);
            }
            _ => {}
        }
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

struct Coordinate<'a> {
    group: &'a str,
    artifact: &'a str,
    kind: &'a str,
    classifier: Option<&'a str>,
    version: &'a str,
}

impl<'a> Coordinate<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        ensure!(text.len() <= 2560, "Invalid Maven coordinate");
        let parts = text.split(':').collect::<Vec<_>>();
        let (group, artifact, kind, classifier, version) = match parts.as_slice() {
            &[group, artifact, version] => (group, artifact, "jar", None, version),
            &[group, artifact, kind, version] => (group, artifact, kind, None, version),
            &[group, artifact, kind, classifier, version] => {
                (group, artifact, kind, Some(classifier), version)
            }
            _ => bail!("Invalid Maven coordinate"),
        };
        ensure!(
            group.len() <= 512
                && group.split('.').all(identifier)
                && identifier(artifact)
                && identifier(kind)
                && classifier.is_none_or(identifier)
                && identifier(&version.replace('+', "-")),
            "Unsafe or unresolved Maven coordinate"
        );
        let classifier = classifier.or(match kind {
            "test-jar" => Some("tests"),
            "ejb-client" => Some("client"),
            "java-source" => Some("sources"),
            "javadoc" => Some("javadoc"),
            _ => None,
        });
        Ok(Self {
            group,
            artifact,
            kind,
            classifier,
            version,
        })
    }

    fn directory(&self, repository: &Path) -> Result<Option<Directory>> {
        let Some(mut directory) = Directory::root(repository)? else {
            return Ok(None);
        };
        for segment in self.group.split('.').chain([self.artifact]) {
            let Some(child) = directory.child(segment)? else {
                return Ok(None);
            };
            directory = child;
        }
        Ok(Some(directory))
    }

    fn is_jar(&self) -> bool {
        matches!(
            self.kind,
            "jar"
                | "bundle"
                | "maven-plugin"
                | "ejb"
                | "ejb-client"
                | "test-jar"
                | "java-source"
                | "javadoc"
        )
    }

    fn jar(&self, version: &str) -> Option<String> {
        self.is_jar().then(|| {
            let suffix = self
                .classifier
                .map_or_else(String::new, |name| format!("-{name}"));
            format!("{}-{version}{suffix}.jar", self.artifact)
        })
    }

    fn sources(&self) -> Option<String> {
        if !self.is_jar() {
            return None;
        }
        let suffix = match self.classifier {
            None | Some("sources") => "sources".to_owned(),
            Some("tests" | "test-sources") => "test-sources".to_owned(),
            Some("javadoc") => return None,
            Some(other) => format!("{other}-sources"),
        };
        Some(format!("{}-{}-{suffix}.jar", self.artifact, self.version))
    }

    fn pom(&self, version: &str) -> String {
        format!("{}-{version}.pom", self.artifact)
    }
}

pub(super) struct Directory {
    path: PathBuf,
    #[cfg(unix)]
    handle: File,
    #[cfg(windows)]
    handles: Vec<std::sync::Arc<File>>,
}

fn optional<T>(result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Directory {
    fn validate(path: &Path) -> Result<()> {
        ensure!(
            path.is_absolute()
                && path.parent().is_some()
                && path.components().take(513).count() <= 512
                && !path.components().any(|part| part == Component::ParentDir)
                && path.to_str().is_some_and(|value| {
                    !value.starts_with("//")
                        && !value.starts_with("\\\\")
                        && value.len() <= 32 * 1024
                        && !value.chars().any(char::is_control)
                }),
            "Expected an absolute local Maven directory"
        );
        Ok(())
    }

    pub(super) fn root(path: &Path) -> Result<Option<Self>> {
        Self::validate(path)?;
        let anchor = path.ancestors().last().context("Missing filesystem root")?;
        let mut directory = Self::open(None, anchor)?.context("Missing filesystem root")?;
        // Never resolve arbitrary links to get a canonical root. Only these macOS
        // system aliases have known destinations, also opened one component at a time.
        #[cfg(target_os = "macos")]
        if path.starts_with("/tmp") || path.starts_with("/var") {
            directory = Self::open(Some(&directory), Path::new("private"))?
                .context("Missing macOS system directory")?;
        }
        for part in path.strip_prefix(anchor)?.components() {
            let Component::Normal(name) = part else {
                bail!("Invalid Maven directory component");
            };
            let Some(child) = Self::open(Some(&directory), Path::new(name))? else {
                return Ok(None);
            };
            directory = child;
        }
        directory.path = path.to_owned();
        Ok(Some(directory))
    }

    pub(super) fn child(&self, name: &str) -> Result<Option<Self>> {
        ensure!(
            identifier(&name.replace('+', "-")),
            "Invalid Maven directory"
        );
        Self::open(Some(self), Path::new(name))
    }

    fn open(parent: Option<&Self>, path: &Path) -> Result<Option<Self>> {
        if parent.is_some() {
            ensure!(
                path.file_name() == Some(path.as_os_str()),
                "Expected one Maven directory component"
            );
            #[cfg(windows)]
            ensure!(
                path.to_str()
                    .is_some_and(|name| !name.contains(':') && !name.ends_with(['.', ' '])),
                "Ambiguous Windows directory"
            );
        }
        let absolute = parent.map_or_else(|| path.to_owned(), |parent| parent.path.join(path));
        #[cfg(unix)]
        let handle = {
            use rustix::fs::{Mode, OFlags, open, openat};
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
            let opened = match parent {
                Some(directory) => openat(&directory.handle, path, flags, Mode::empty()),
                None => open(path, flags, Mode::empty()),
            };
            let Some(directory) = optional(opened.map_err(io::Error::from))? else {
                return Ok(None);
            };
            File::from(directory)
        };
        #[cfg(windows)]
        let handles = {
            use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
            // Windows lacks openat. Keep the entire checked chain open without
            // FILE_SHARE_DELETE so a junction cannot replace an ancestor mid-read.
            let Some(handle) = optional(
                File::options()
                    .access_mode(0x80) // FILE_READ_ATTRIBUTES
                    .share_mode(0x3) // FILE_SHARE_READ | FILE_SHARE_WRITE
                    .custom_flags(0x0220_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                    .open(&absolute),
            )?
            else {
                return Ok(None);
            };
            let metadata = handle.metadata()?;
            ensure!(
                metadata.is_dir() && metadata.file_attributes() & 0x400 == 0,
                "Maven directory reparse point"
            );
            let mut handles = parent
                .map(|directory| directory.handles.clone())
                .unwrap_or_default();
            ensure!(handles.len() < 512, "Maven directory nesting limit");
            handles.push(std::sync::Arc::new(handle));
            handles
        };
        #[cfg(not(any(unix, windows)))]
        {
            let Some(metadata) = optional(absolute.symlink_metadata())? else {
                return Ok(None);
            };
            ensure!(
                metadata.is_dir() && !metadata.is_symlink(),
                "Unsafe Maven directory"
            );
            if let Some(parent) = parent {
                ensure!(
                    absolute.canonicalize()?.parent()
                        == Some(parent.path.canonicalize()?.as_path()),
                    "Unsafe Maven directory"
                );
            }
        }
        Ok(Some(Self {
            path: absolute,
            #[cfg(unix)]
            handle,
            #[cfg(windows)]
            handles,
        }))
    }

    fn file(&self, name: &str) -> Result<Option<File>> {
        ensure!(
            identifier(&name.replace('+', "-")),
            "Invalid Maven filename"
        );
        self.regular_file(name)
    }

    pub(super) fn regular_file(&self, name: &str) -> Result<Option<File>> {
        // Test reports may use Unicode class names and '$' for nested classes.
        ensure!(
            !name.is_empty()
                && !name.starts_with('.')
                && !name.ends_with('.')
                && !name.contains("..")
                && name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+' | '$')),
            "Invalid Maven filename"
        );
        #[cfg(unix)]
        let opened = {
            use rustix::fs::{Mode, OFlags, openat};
            // An open directory descriptor pins each component if a cache refresh races us.
            openat(
                &self.handle,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(io::Error::from)
        };
        #[cfg(not(unix))]
        let opened = {
            let path = self.path.join(name);
            let Some(metadata) = optional(path.symlink_metadata())? else {
                return Ok(None);
            };
            ensure!(
                metadata.is_file()
                    && path.canonicalize()?.parent() == Some(self.path.canonicalize()?.as_path()),
                "Unsafe Maven file"
            );
            let mut options = File::options();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
            }
            options.read(true).open(path)
        };
        let Some(file) = optional(opened)? else {
            return Ok(None);
        };
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "Expected a regular Maven file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(metadata.nlink() == 1, "Unexpected Maven hard link");
        }
        #[cfg(windows)]
        windows_file_identity(&file)?;
        Ok(Some(file))
    }

    fn text(&self, name: &str, limit: u64) -> Result<Option<String>> {
        let Some(file) = self.file(name)? else {
            return Ok(None);
        };
        ensure!(file.metadata()?.len() <= limit, "Oversized Maven file");
        let mut text = String::new();
        file.take(limit + 1).read_to_string(&mut text)?;
        ensure!(
            text.len() as u64 <= limit && !text.contains('\0'),
            "Invalid Maven text file"
        );
        Ok(Some(text))
    }

    fn names(&self) -> Result<Vec<String>> {
        Ok(self.matching_names(1024, identifier)?.unwrap_or_default())
    }

    pub(super) fn matching_names(
        &self,
        limit: usize,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Option<Vec<String>>> {
        #[cfg(unix)]
        let entries = rustix::fs::Dir::read_from(&self.handle)?
            .map(|entry| entry.map(|entry| entry.file_name().to_str().ok().map(str::to_owned)));
        #[cfg(not(unix))]
        let entries = self
            .path
            .read_dir()?
            .map(|entry| entry.map(|entry| entry.file_name().into_string().ok()));
        let mut names = Vec::new();
        for (index, entry) in entries.enumerate() {
            if index >= limit {
                return Ok(None);
            }
            if let Some(name) = entry?
                && matches(&name)
            {
                names.push(name);
            }
        }
        names.sort_unstable();
        Ok(Some(names))
    }
}

fn origins(tracking: &str, filename: &str) -> Vec<Origin> {
    tracking
        .lines()
        .filter_map(|line| {
            let (file, id) = line.strip_suffix('=')?.split_once('>')?;
            if file != filename {
                return None;
            }
            match id {
                "" => Some(Origin::Local),
                "central" => Some(Origin::Central),
                id if identifier(id) => Some(Origin::Other(id.to_owned())),
                _ => None,
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

// Maven's qualifiers and custom version schemes do not follow SemVer. Only compare
// ordinary decimal releases, treating trailing zero components as equivalent.
fn release(version: &str) -> Option<[u32; 4]> {
    let mut numbers = [0; 4];
    for (index, component) in version.split('.').enumerate() {
        if !component.bytes().all(|byte| byte.is_ascii_digit())
            || (component.len() > 1 && component.starts_with('0'))
        {
            return None;
        }
        *numbers.get_mut(index)? = component.parse().ok()?;
    }
    Some(numbers)
}

fn metadata_versions(xml: &str, coordinate: &Coordinate<'_>) -> Option<BTreeSet<String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let mut stack = Vec::new();
    let mut text = String::new();
    let mut group = None;
    let mut artifact = None;
    let mut versions = BTreeSet::new();
    let mut closed = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) if !closed && stack.len() < 16 && tag.len() <= 4096 => {
                if matches!(
                    stack.last(),
                    Some(&("groupId" | "artifactId" | "version" | "release"))
                ) {
                    return None;
                }
                let name = match tag.name().as_ref() {
                    b"metadata" if stack.is_empty() => "metadata",
                    _ if stack.is_empty() => return None,
                    b"groupId" => "groupId",
                    b"artifactId" => "artifactId",
                    b"versioning" => "versioning",
                    b"versions" => "versions",
                    b"version" => "version",
                    b"release" => "release",
                    _ => "",
                };
                stack.push(name);
                text.clear();
            }
            Event::End(_) => {
                let value = text.trim();
                match stack.as_slice() {
                    ["metadata", "groupId"] if group.is_none() => group = Some(value.to_owned()),
                    ["metadata", "artifactId"] if artifact.is_none() => {
                        artifact = Some(value.to_owned())
                    }
                    ["metadata", "groupId" | "artifactId"] => return None,
                    ["metadata", "versioning", "versions", "version"]
                    | ["metadata", "versioning", "release"]
                        if release(value).is_some() =>
                    {
                        versions.insert(value.to_owned());
                    }
                    _ => {}
                }
                stack.pop()?;
                text.clear();
                closed = stack.is_empty();
            }
            Event::Text(value) => {
                let value = value.decode().ok()?;
                if (stack.is_empty() && !value.trim().is_empty()) || text.len() + value.len() > 1024
                {
                    return None;
                }
                text.push_str(&value);
            }
            Event::Decl(_) if stack.is_empty() && !closed => {}
            Event::Comment(_) => {}
            Event::Eof => break,
            _ => return None,
        }
    }
    (closed
        && group.as_deref() == Some(coordinate.group)
        && artifact.as_deref() == Some(coordinate.artifact))
    .then_some(versions)
}

fn upgrade(directory: &Directory, coordinate: &Coordinate<'_>) -> Result<Option<Upgrade>> {
    let Some(current) = release(coordinate.version) else {
        return Ok(None);
    };
    if !coordinate.is_jar() && coordinate.kind != "pom" {
        return Ok(None);
    }
    let mut candidates = BTreeMap::<_, Vec<String>>::new();
    let mut metadata_count = 0;
    for name in directory.names()? {
        if let Some(version) = release(&name) {
            if version > current {
                candidates.entry((version, name)).or_default();
            }
        } else if coordinate.classifier.is_none()
            && (name == "maven-metadata.xml"
                || (name.starts_with("maven-metadata-") && name.ends_with(".xml")))
        {
            // Artifact-level metadata cannot establish that a particular classifier exists.
            metadata_count += 1;
            if metadata_count > 8 {
                return Ok(None);
            }
            if let Some(xml) = directory.text(&name, 256 * 1024)?
                && let Some(versions) = metadata_versions(&xml, coordinate)
            {
                for version in versions {
                    if let Some(key) = release(&version)
                        && key > current
                    {
                        candidates
                            .entry((key, version))
                            .or_default()
                            .push(name.clone());
                    }
                }
            }
        }
    }
    for ((_, version), metadata) in candidates.into_iter().rev() {
        let cached = if let Some(folder) = directory.child(&version)? {
            if let Some(jar) = coordinate.jar(&version) {
                folder
                    .file(&jar)?
                    .is_some_and(|mut file| jar_footer(&mut file).is_ok())
            } else {
                folder.file(&coordinate.pom(&version))?.is_some_and(|file| {
                    file.metadata()
                        .is_ok_and(|metadata| (1..=MAX_TEXT).contains(&metadata.len()))
                })
            }
        } else {
            false
        };
        if cached || !metadata.is_empty() {
            return Ok(Some(Upgrade {
                version,
                cached,
                metadata,
            }));
        }
    }
    Ok(None)
}

fn jar_footer(file: &mut File) -> Result<[u8; 22]> {
    let length = file.metadata()?.len();
    ensure!((22..=MAX_JAR).contains(&length), "Invalid JAR size");
    let mut footer = [0; 22];
    file.seek(SeekFrom::End(-22))?;
    file.read_exact(&mut footer)?;
    let count = u16::from_le_bytes([footer[10], footer[11]]);
    let size = u32::from_le_bytes(footer[12..16].try_into()?);
    let offset = u32::from_le_bytes(footer[16..20].try_into()?);
    ensure!(
        footer.starts_with(b"PK\x05\x06\0\0\0\0")
            && footer.ends_with(&[0, 0])
            && footer[8..10] == footer[10..12]
            && count <= MAX_ENTRIES
            && u32::from(count) * 46 <= size
            && size <= MAX_DIRECTORY
            && u64::from(offset) + u64::from(size) + 22 == length,
        "Unsupported JAR directory"
    );
    Ok(footer)
}

fn safe_path(name: &str) -> bool {
    name.len() <= 1024
        && !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
        && name
            .strip_suffix('/')
            .unwrap_or(name)
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn check_records(mut records: &[u8], count: u16) -> Result<()> {
    for _ in 0..count {
        let header = records
            .first_chunk::<46>()
            .context("Truncated JAR directory")?;
        let flags = u16::from_le_bytes([header[8], header[9]]);
        let name = u16::from_le_bytes([header[28], header[29]]) as usize;
        let extra = u16::from_le_bytes([header[30], header[31]]) as usize;
        let comment = u16::from_le_bytes([header[32], header[33]]) as usize;
        ensure!(
            header.starts_with(b"PK\x01\x02")
                && flags & !0x080e == 0
                && header[34..36] == [0, 0]
                && name <= 1024
                && matches!(u16::from_le_bytes([header[10], header[11]]), 0 | 8),
            "Unsupported JAR entry"
        );
        // async_zip 0.0.18 assumes well-sized extra fields on one error path.
        let mut fields = records
            .get(46 + name..46 + name + extra)
            .context("Truncated JAR extra data")?;
        let mut field_count = 0;
        while !fields.is_empty() {
            let field = fields.first_chunk::<4>().context("Truncated JAR field")?;
            field_count += 1;
            ensure!(
                field_count <= 16 && field[..2] != [1, 0],
                "Unsupported JAR extension"
            );
            let size = u16::from_le_bytes([field[2], field[3]]) as usize;
            fields = fields.get(4 + size..).context("Invalid JAR field length")?;
        }
        records = records
            .get(46 + name + extra + comment..)
            .context("Truncated JAR record")?;
    }
    ensure!(records.is_empty(), "Unexpected JAR directory data");
    Ok(())
}

pub(crate) type JarIndex = ZipFileReader<Cursor<Vec<u8>>>;

pub(crate) async fn validate_binary_jar(file: &mut File) -> Result<()> {
    jar_index(file).await?;
    Ok(())
}

pub(crate) async fn jar_index(file: &mut File) -> Result<(JarIndex, u64)> {
    let mut footer = jar_footer(file)?;
    let count = u16::from_le_bytes([footer[10], footer[11]]);
    let size = u32::from_le_bytes(footer[12..16].try_into()?);
    let offset = u64::from(u32::from_le_bytes(footer[16..20].try_into()?));
    let mut directory = vec![0; size as usize];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut directory)?;
    check_records(&directory, count)?;
    // Parse a bounded, immutable directory snapshot. async_zip reserves the declared
    // entry count before validating records, including any ZIP64 override.
    footer[16..20].fill(0);
    ensure!(
        !directory
            .last_chunk::<20>()
            .is_some_and(|bytes| bytes.starts_with(b"PK\x06\x07"))
            && !footer[4..].windows(4).any(|window| window == b"PK\x05\x06"),
        "Ambiguous JAR directory"
    );
    directory.extend_from_slice(&footer);
    let index = ZipFileReader::new(Cursor::new(directory)).await?;
    let mut names = BTreeSet::new();
    let mut remaining = 512 * 1024 * 1024u64;
    for entry in index.file().entries() {
        let name = entry.filename().as_str()?;
        let attributes = entry.external_file_attribute();
        let mode = (attributes >> 16) & 0o170000;
        ensure!(
            safe_path(name)
                && entry.filename().alternative().is_none()
                && names.insert(name.trim_end_matches('/'))
                && attributes & 0x400 == 0
                && if entry.dir()? {
                    matches!(mode, 0 | 0o040000) && entry.uncompressed_size() == 0
                } else {
                    matches!(mode, 0 | 0o100000)
                },
            "Unsafe or duplicate JAR entry"
        );
        ensure!(
            entry.compressed_size() <= MAX_JAR
                && entry.uncompressed_size() <= MAX_JAR
                && entry.header_offset() + 30 + name.len() as u64 + entry.compressed_size()
                    <= offset,
            "Invalid JAR entry size"
        );
        remaining = remaining
            .checked_sub(entry.uncompressed_size())
            .context("Oversized JAR contents")?;
    }
    Ok((index, offset))
}

/// Run on a background executor with an independently trusted, local repository root.
/// Returned paths are display evidence. Reopen attachments by coordinate, not by path.
pub async fn inspect(repository: &Path, coordinate: &str) -> Result<Artifact> {
    let coordinate = Coordinate::parse(coordinate)?;
    let Some(directory) = coordinate.directory(repository)? else {
        return Ok(Artifact::default());
    };
    let mut artifact = Artifact {
        upgrade: upgrade(&directory, &coordinate)?,
        ..Artifact::default()
    };
    let Some(folder) = directory.child(coordinate.version)? else {
        return Ok(artifact);
    };
    let tracking = folder
        .text("_remote.repositories", 64 * 1024)?
        .unwrap_or_default();
    let pom = coordinate.pom(coordinate.version);
    if let Some(file) = folder.file(&pom)? {
        ensure!(file.metadata()?.len() <= MAX_TEXT, "Oversized Maven POM");
        artifact.pom = Some(folder.path.join(&pom));
        artifact.pom_origins = origins(&tracking, &pom);
    }
    if let Some(name) = coordinate.jar(coordinate.version)
        && let Some(mut file) = folder.file(&name)?
    {
        let (index, _) = jar_index(&mut file).await?;
        for entry in index.file().entries() {
            if !entry.dir()? {
                artifact.index(entry.filename().as_str()?);
            }
        }
        artifact.jar = Some(folder.path.join(&name));
        artifact.origins = origins(&tracking, &name);
        artifact.packages.sort_unstable();
        artifact.packages.dedup();
        artifact.classes.sort_unstable();
        artifact.resources.sort_unstable();
    }
    if let Some(name) = coordinate.sources()
        && let Some(mut file) = folder.file(&name)?
    {
        let (index, _) = jar_index(&mut file).await?;
        for entry in index.file().entries() {
            let path = entry.filename().as_str()?;
            if path.ends_with(".java") {
                artifact.source_files.push(path.to_owned());
            }
        }
        artifact.sources = Some(folder.path.join(&name));
        artifact.source_origins = origins(&tracking, &name);
        artifact.source_files.sort_unstable();
    }
    Ok(artifact)
}

fn version_directory(repository: &Path, coordinate: &Coordinate<'_>) -> Result<Directory> {
    coordinate
        .directory(repository)?
        .context("Maven artifact is not cached")?
        .child(coordinate.version)?
        .context("Maven version is not cached")
}

pub async fn read_pom(repository: &Path, coordinate: &str) -> Result<String> {
    let coordinate = Coordinate::parse(coordinate)?;
    version_directory(repository, &coordinate)?
        .text(&coordinate.pom(coordinate.version), MAX_TEXT)?
        .context("Maven POM is not cached")
}

pub fn read_module_pom(reactor: &Path, module: &Path) -> Result<String> {
    module_directory(reactor, module)?
        .text("pom.xml", MAX_TEXT)?
        .context("Missing module POM")
}

pub(super) fn module_directory(reactor: &Path, module: &Path) -> Result<Directory> {
    Directory::validate(module)?;
    let relative = module
        .strip_prefix(reactor)
        .context("Module outside this Maven reactor")?;
    for ancestor in reactor.ancestors() {
        if let Some(name) = ancestor.file_name() {
            let name = name
                .to_str()
                .context("Invalid Maven reactor directory")?
                .to_ascii_lowercase();
            // A standalone reactor can live under another build's output directory.
            ensure!(
                (ancestor != reactor && name == "target") || !super::excluded_directory(&name),
                "Reserved Maven reactor directory"
            );
        }
    }
    let mut directory = Directory::root(reactor)?.context("Maven reactor is missing")?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("Invalid Maven module directory");
        };
        let name = name.to_str().context("Invalid Maven module name")?;
        ensure!(
            !super::excluded_directory(&name.to_ascii_lowercase()) && !name.contains(['\\', ':']),
            "Reserved Maven module directory"
        );
        directory = Directory::open(Some(&directory), Path::new(name))?
            .context("Maven module is missing")?;
    }
    Ok(directory)
}

pub async fn read_source(repository: &Path, coordinate: &str, entry: &str) -> Result<String> {
    ensure!(
        safe_path(entry) && entry.ends_with(".java"),
        "Expected a Java source entry"
    );
    let coordinate = Coordinate::parse(coordinate)?;
    let sources = coordinate.sources().context("No source classifier")?;
    let mut file = version_directory(repository, &coordinate)?
        .file(&sources)?
        .context("Maven sources are not cached")?;
    let (index, directory_offset) = jar_index(&mut file).await?;
    read_checked_entry(file, index, directory_offset, entry, MAX_TEXT).await
}

pub(crate) async fn processor_services(repository: &Path, key: &str) -> Result<Vec<String>> {
    const SERVICE: &str = "META-INF/services/javax.annotation.processing.Processor";
    let coordinate = Coordinate::parse(key)?;
    let binary = coordinate
        .jar(coordinate.version)
        .context("Not a processor JAR")?;
    let mut file = version_directory(repository, &coordinate)?
        .file(&binary)?
        .context("Processor is not cached")?;
    let (index, offset) = jar_index(&mut file).await?;
    if !index
        .file()
        .entries()
        .iter()
        .any(|entry| entry.filename().as_str().ok() == Some(SERVICE))
    {
        return Ok(Vec::new());
    }
    let text = read_checked_entry(file, index, offset, SERVICE, 64 * 1024).await?;
    let mut services = BTreeSet::new();
    for raw in text.lines() {
        let name = raw.split('#').next().unwrap_or_default().trim();
        if !name.is_empty() {
            ensure!(
                crate::java_annotation_processing::class_name(name) && services.len() < 128,
                "Invalid processor provider"
            );
            services.insert(name.to_owned());
        }
    }
    Ok(services.into_iter().collect())
}

#[cfg(windows)]
fn windows_file_identity(file: &File) -> Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns this open handle throughout the call and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 && info.nNumberOfLinks == 1,
        "Maven reparse point or hard link"
    );
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

fn open_jar(path: &Path) -> Result<(Directory, File)> {
    ensure!(
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jar")),
        "Expected a JAR file"
    );
    let directory = Directory::root(path.parent().context("Missing JAR parent")?)?
        .context("Missing JAR directory")?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid JAR filename")?;
    let file = directory.regular_file(name)?.context("Missing JAR file")?;
    Ok((directory, file))
}

#[derive(PartialEq, Eq)]
struct JarStamp {
    identity: (u64, u64),
    length: u64,
    modified: std::time::SystemTime,
}

impl JarStamp {
    fn read(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(metadata.nlink() == 1, "Linked or removed JAR");
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let identity = windows_file_identity(file)?;
        #[cfg(not(any(unix, windows)))]
        let identity = bail!("Persistent JAR identities are unavailable");
        Ok(Self {
            identity,
            length: metadata.len(),
            modified: metadata.modified()?,
        })
    }

    fn verify(&self, path: &Path, file: &File) -> Result<()> {
        // A cache refresh can replace a parent directory while the original handle remains valid.
        let (_directory, current) = open_jar(path)?;
        ensure!(
            *self == Self::read(file)? && *self == Self::read(&current)?,
            "JAR changed during read"
        );
        Ok(())
    }
}

fn class_version(entry: &str, binary: &str) -> Option<u32> {
    let (version, path) = entry.strip_prefix("META-INF/versions/")?.split_once('/')?;
    if path != binary
        || version.starts_with('0')
        || !version.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    version.parse().ok().filter(|version| *version >= 9)
}

fn multi_release(mut bytes: &[u8]) -> Result<bool> {
    // Manifest lines can be folded between UTF-8 bytes. Only the main section controls versioning.
    let mut header = Vec::new();
    let mut enabled = None;
    loop {
        let end = bytes
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))
            .unwrap_or(bytes.len());
        let (line, rest) = bytes.split_at(end);
        bytes = match rest {
            [b'\r', b'\n', tail @ ..] | [_, tail @ ..] => tail,
            [] => &[],
        };
        if let Some(continuation) = line.strip_prefix(b" ") {
            ensure!(!header.is_empty(), "Invalid manifest continuation");
            header.extend_from_slice(continuation);
            continue;
        }
        if !header.is_empty() {
            let (name, value) = str::from_utf8(&header)?
                .split_once(": ")
                .context("Invalid JAR manifest header")?;
            if name.eq_ignore_ascii_case("Multi-Release") {
                ensure!(enabled.is_none(), "Duplicate Multi-Release header");
                enabled = Some(value.eq_ignore_ascii_case("true"));
            }
        }
        if line.is_empty() {
            return Ok(enabled.unwrap_or(false));
        }
        header.clear();
        header.extend_from_slice(line);
    }
}

pub(crate) async fn read_class(
    path: &Path,
    internal: &str,
    release: Option<u32>,
) -> Result<Vec<u8>> {
    const MANIFEST: &str = "META-INF/MANIFEST.MF";
    ensure!(
        safe_path(internal)
            && !internal.contains('.')
            && crate::java_annotation_processing::class_name(&internal.replace('/', ".")),
        "Invalid Java binary name"
    );
    let (_directory, mut file) = open_jar(path)?;
    let stamp = JarStamp::read(&file)?;
    let (index, offset) = jar_index(&mut file).await?;
    let binary = format!("{internal}.class");
    let mut selected = binary.as_str();
    let mut versioned = None;
    let mut manifest = false;
    for entry in index.file().entries() {
        let name = entry.filename().as_str()?;
        if name == MANIFEST {
            manifest = true;
        } else if let Some(version) = class_version(name, &binary)
            && release.is_none_or(|target| version <= target)
            && versioned.is_none_or(|(best, _)| version > best)
        {
            versioned = Some((version, name));
        }
    }
    if let Some((_, name)) = versioned
        && manifest
    {
        let bytes =
            read_checked_bytes(file.try_clone()?, &index, offset, MANIFEST, MAX_TEXT).await?;
        if multi_release(&bytes)? {
            ensure!(release.is_some(), "Unknown target for multi-release class");
            selected = name;
        }
    }
    ensure!(
        JarStamp::read(&file)? == stamp,
        "JAR changed during indexing"
    );
    let bytes = read_checked_bytes(file.try_clone()?, &index, offset, selected, MAX_CLASS).await?;
    stamp.verify(path, &file)?;
    Ok(bytes)
}

async fn read_checked_entry(
    file: File,
    index: JarIndex,
    directory_offset: u64,
    entry: &str,
    limit: u64,
) -> Result<String> {
    let bytes = read_checked_bytes(file, &index, directory_offset, entry, limit).await?;
    ensure!(!bytes.contains(&0), "Invalid Java source data");
    String::from_utf8(bytes).map_err(|_| anyhow!("Expected UTF-8 Java source"))
}

pub(crate) async fn read_checked_bytes(
    mut file: File,
    index: &JarIndex,
    directory_offset: u64,
    entry: &str,
    limit: u64,
) -> Result<Vec<u8>> {
    let (position, source) = index
        .file()
        .entries()
        .iter()
        .enumerate()
        .find(|(_, file)| file.filename().as_str().ok() == Some(entry))
        .context("Missing JAR entry")?;
    let size = source.uncompressed_size();
    let checksum = source.crc32();
    ensure!(
        size <= limit && source.compressed_size() <= limit,
        "Oversized JAR entry"
    );

    // The seek reader skips the local name. Check it before trusting the data offset.
    let mut header = [0u8; 30];
    file.seek(SeekFrom::Start(source.header_offset()))?;
    file.read_exact(&mut header)?;
    let flags = u16::from_le_bytes([header[6], header[7]]);
    let method = u16::from_le_bytes([header[8], header[9]]);
    let name_length = u16::from_le_bytes([header[26], header[27]]);
    let extra_length = u16::from_le_bytes([header[28], header[29]]);
    ensure!(
        header.starts_with(b"PK\x03\x04")
            && flags & !0x080e == 0
            && method == u16::from(source.compression())
            && entry.len() == usize::from(name_length)
            && source.header_offset()
                + 30
                + u64::from(name_length)
                + u64::from(extra_length)
                + source.compressed_size()
                <= directory_offset,
        "Invalid JAR entry header"
    );
    let mut name = vec![0; entry.len()];
    file.read_exact(&mut name)?;
    ensure!(name == entry.as_bytes(), "Mismatched JAR entry name");
    let mut archive = ZipFileReader::from_raw_parts(
        BufReader::new(smol::fs::File::from(file)),
        index.file().clone(),
    );
    let mut reader = archive.reader_without_entry(position).await?;
    let mut bytes = Vec::new();
    (&mut reader).take(size + 1).read_to_end(&mut bytes).await?;
    ensure!(
        bytes.len() as u64 == size && checksum == reader.compute_hash(),
        "Invalid JAR entry data"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use std::fs;

    const COORDINATE: &str = "org.example:demo:1.9";
    const SOURCE: &str = "org/example/Worker.java";
    const INTERNAL: &str = "org/example/Worker$Nested";
    const BINARY: &str = "org/example/Worker$Nested.class";
    const MANIFEST: &str = "META-INF/MANIFEST.MF";
    const JAVA_17: &str = "META-INF/versions/17/org/example/Worker$Nested.class";

    fn repository() -> Result<(tempfile::TempDir, PathBuf)> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("org/example/demo/1.9");
        fs::create_dir_all(&folder)?;
        Ok((root, folder))
    }

    async fn jar(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
        let mut writer = ZipFileWriter::new(Vec::new());
        for &(name, contents) in entries {
            writer
                .write_entry_whole(
                    ZipEntryBuilder::new(name.into(), Compression::Deflate),
                    contents,
                )
                .await?;
        }
        Ok(writer.close().await?)
    }

    async fn class_from_bytes(
        bytes: &[u8],
        internal: &str,
        target: Option<u32>,
    ) -> Result<Vec<u8>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("demo.jar");
        fs::write(&path, bytes)?;
        read_class(&path, internal, target).await
    }

    #[cfg(unix)]
    #[test]
    fn class_bytes_reject_non_jar_paths_and_linked_archives() -> Result<()> {
        use std::os::unix::fs::symlink;
        smol::block_on(async {
            let (root, folder) = repository()?;
            let path = folder.join("demo.jar");
            let bytes = jar(&[(BINARY, b"data")]).await?;
            fs::write(&path, &bytes)?;
            let wrong_type = folder.join("demo.zip");
            fs::write(&wrong_type, &bytes)?;
            let alias = root.path().join("alias");
            let link = root.path().join("linked.jar");
            symlink(&folder, &alias)?;
            symlink(&path, &link)?;
            for invalid in [
                wrong_type,
                link,
                alias.join("demo.jar"),
                folder.join("../1.9/demo.jar"),
            ] {
                assert!(read_class(&invalid, INTERNAL, None).await.is_err());
            }
            assert_eq!(read_class(&path, INTERNAL, None).await?, b"data");
            fs::hard_link(&path, folder.join("hard.jar"))?;
            assert!(read_class(&path, INTERNAL, None).await.is_err());
            Ok(())
        })
    }

    #[test]
    fn class_bytes_recheck_identity_and_modification_after_opening() -> Result<()> {
        let (_root, folder) = repository()?;
        let path = folder.join("demo.jar");
        fs::write(&path, b"first")?;
        let file = File::open(&path)?;
        let before = JarStamp::read(&file)?;
        before.verify(&path, &file)?;
        let modified = before.modified + std::time::Duration::from_secs(10);
        File::options()
            .write(true)
            .open(&path)?
            .set_modified(modified)?;
        assert!(before.verify(&path, &file).is_err());
        let before = JarStamp::read(&file)?;
        fs::rename(&path, folder.join("old.jar"))?;
        fs::write(&path, b"other")?;
        File::options()
            .write(true)
            .open(&path)?
            .set_modified(before.modified)?;
        assert!(before.verify(&path, &file).is_err());
        Ok(())
    }

    #[test]
    fn class_bytes_select_only_eligible_versions_of_the_exact_binary_name() -> Result<()> {
        smol::block_on(async {
            let bytes = jar(&[
                (
                    MANIFEST,
                    b"Manifest-Version: 1.0\r\nmULTI-Release: Tr\r\n Ue\r\n\r\n",
                ),
                (BINARY, b"\xca\xfe\xba\xbe\0\x08"),
                (JAVA_17, b"17"),
                ("META-INF/versions/9/org/example/Worker$Nested.class", b"9"),
                ("META-INF/versions/8/org/example/Worker$Nested.class", b"8"),
                (
                    "META-INF/versions/018/org/example/Worker$Nested.class",
                    b"018",
                ),
                (
                    "META-INF/versions/21/org/example/Worker$Nested.class",
                    b"21",
                ),
                (
                    "META-INF/versions/20/extra/org/example/Worker$Nested.class",
                    b"other",
                ),
                ("org/example/Worker.class", b"outer"),
            ])
            .await?;
            for (target, expected) in [
                (8, b"\xca\xfe\xba\xbe\0\x08".as_slice()),
                (9, b"9"),
                (16, b"9"),
                (17, b"17"),
                (20, b"17"),
                (21, b"21"),
                (25, b"21"),
            ] {
                assert_eq!(
                    class_from_bytes(&bytes, INTERNAL, Some(target)).await?,
                    expected
                );
            }
            assert!(class_from_bytes(&bytes, INTERNAL, None).await.is_err());
            assert_eq!(
                class_from_bytes(&bytes, "org/example/Worker", None).await?,
                b"outer"
            );
            Ok(())
        })
    }

    #[test]
    fn class_bytes_require_the_main_manifest_to_enable_version_overrides() -> Result<()> {
        smol::block_on(async {
            for manifest in [
                None,
                Some(b"Manifest-Version: 1.0\nMulti-Release: false\n".as_slice()),
                Some(b"Manifest-Version: 1.0\n\nName: a\nMulti-Release: true\n"),
                Some(b"Manifest-Version: 1.0\nOther: text\n Multi-Release: true\n"),
            ] {
                let mut entries = vec![(JAVA_17, b"versioned".as_slice()), (BINARY, b"root")];
                if let Some(value) = manifest {
                    entries.push((MANIFEST, value));
                }
                let bytes = jar(&entries).await?;
                for target in [None, Some(17)] {
                    assert_eq!(class_from_bytes(&bytes, INTERNAL, target).await?, b"root");
                }
            }
            let bytes = jar(&[(JAVA_17, b"only")]).await?;
            assert!(class_from_bytes(&bytes, INTERNAL, Some(17)).await.is_err());
            let bytes = jar(&[(MANIFEST, b"Multi-Release: true\r\r"), (JAVA_17, b"only")]).await?;
            assert!(class_from_bytes(&bytes, INTERNAL, Some(16)).await.is_err());
            assert!(class_from_bytes(&bytes, INTERNAL, None).await.is_err());
            assert_eq!(class_from_bytes(&bytes, INTERNAL, Some(17)).await?, b"only");
            Ok(())
        })
    }

    #[test]
    fn class_bytes_reject_ambiguous_names_and_damaged_archives() -> Result<()> {
        smol::block_on(async {
            for bytes in [
                jar(&[(BINARY, b"first"), (BINARY, b"second")]).await?,
                jar(&[(BINARY, b"ok"), ("../other", b"bad")]).await?,
                jar(&[
                    (MANIFEST, b"Multi-Release: false\nMulti-Release: true\n"),
                    (BINARY, b"base"),
                    (JAVA_17, b"other"),
                ])
                .await?,
            ] {
                assert!(class_from_bytes(&bytes, INTERNAL, Some(17)).await.is_err());
            }
            let bytes = jar(&[(BINARY, b"data"), (JAVA_17, b"versioned")]).await?;
            for name in [
                "org/example/Worker$Nested.class",
                "../org/example/Worker$Nested",
                "META-INF/versions/17/org/example/Worker$Nested",
                "org.example.Worker$Nested",
            ] {
                assert!(class_from_bytes(&bytes, name, Some(17)).await.is_err());
            }
            let central = bytes
                .windows(4)
                .position(|window| window == b"PK\x01\x02")
                .context("header")?;
            for index in [30, central + 16, central + 24] {
                let mut damaged = bytes.clone();
                damaged[index] ^= 1;
                assert!(
                    class_from_bytes(&damaged, INTERNAL, Some(17))
                        .await
                        .is_err()
                );
            }
            Ok(())
        })
    }

    #[test]
    fn class_bytes_keep_separate_binary_and_text_limits() -> Result<()> {
        smol::block_on(async {
            let data = vec![0; MAX_TEXT as usize + 1];
            let bytes = jar(&[(BINARY, &data)]).await?;
            assert_eq!(class_from_bytes(&bytes, INTERNAL, None).await?, data);
            let data = vec![0; 16 * 1024 * 1024 + 1];
            let bytes = jar(&[(BINARY, &data)]).await?;
            assert!(class_from_bytes(&bytes, INTERNAL, None).await.is_err());
            let (root, folder) = repository()?;
            for text in [b"\0".as_slice(), b"\xff", &[b' '; 65537]] {
                let service = "META-INF/services/javax.annotation.processing.Processor";
                fs::write(folder.join("demo-1.9.jar"), jar(&[(service, text)]).await?)?;
                assert!(processor_services(root.path(), COORDINATE).await.is_err());
                if text.len() < 2 {
                    fs::write(
                        folder.join("demo-1.9-sources.jar"),
                        jar(&[(SOURCE, text)]).await?,
                    )?;
                    assert!(read_source(root.path(), COORDINATE, SOURCE).await.is_err());
                }
            }
            Ok(())
        })
    }

    #[test]
    fn package_class_resource_and_source_views_preserve_exact_evidence() -> Result<()> {
        smol::block_on(async {
            let (root, folder) = repository()?;
            let root = root.path();
            let binary = jar(&[
                ("org/example/Worker.class", b""),
                ("org/example/Worker$Nested.class", b""),
                ("org/example/task/Task.class", b""),
                (
                    "META-INF/services/javax.annotation.processing.Processor",
                    b"",
                ),
                ("META-INF/spring.factories", b""),
                ("META-INF/native/library.so", b""),
                ("config/default.properties", b""),
            ])
            .await?;
            fs::write(folder.join("demo-1.9.jar"), binary)?;
            let source = "package org.example;\nclass Worker {}\n";
            fs::write(
                folder.join("demo-1.9-sources.jar"),
                jar(&[(SOURCE, source.as_bytes()), ("META-INF/MANIFEST.MF", b"")]).await?,
            )?;
            fs::write(folder.join("demo-1.9.pom"), "<project/>")?;
            fs::write(
                folder.join("_remote.repositories"),
                "# resolver\ndemo-1.9-test.jar>unrelated=\ndemo-1.9.jar>central=\n\
                demo-1.9.jar>central=\ndemo-1.9-sources.jar>internal-mirror=\n\
                demo-1.9.pom>=\ndemo-1.9.jar>unknown/id=\ndemo-1.9.jar>other=unexpected\n",
            )?;
            let artifact = inspect(root, COORDINATE).await?;
            assert_eq!(artifact, inspect(root, "org.example:demo:jar:1.9").await?);
            assert_eq!(artifact.origins, [Origin::Central]);
            assert_eq!(
                artifact.source_origins,
                [Origin::Other("internal-mirror".into())]
            );
            assert_eq!(artifact.pom_origins, [Origin::Local]);
            assert_eq!(artifact.packages, ["org.example", "org.example.task"]);
            assert_eq!(
                artifact.page(EntryKind::Class, "WORKER", 1, 1),
                ["org.example.Worker$Nested"]
            );
            assert_eq!(
                artifact.page(EntryKind::Resource, "config/", 0, 5),
                ["config/default.properties"]
            );
            assert_eq!(artifact.page(EntryKind::Source, "", 0, 5), [SOURCE]);
            assert_eq!(
                artifact.source_for("org.example.Worker$Nested"),
                Some(SOURCE)
            );
            assert_eq!(artifact.source_for("other.Worker"), None);
            assert_eq!(artifact.source_for("org.example.task.Task"), None);
            assert_eq!(
                artifact.risks,
                BTreeSet::from([
                    UsageRisk::ServiceLoader,
                    UsageRisk::AnnotationProcessor,
                    UsageRisk::Framework,
                    UsageRisk::Runtime,
                    UsageRisk::Resources,
                ])
            );
            assert_eq!(read_source(root, COORDINATE, SOURCE).await?, source);
            assert_eq!(read_pom(root, COORDINATE).await?, "<project/>");
            let pom = inspect(root, "org.example:demo:pom:1.9").await?;
            assert!(pom.pom.is_some() && pom.jar.is_none() && pom.sources.is_none());
            assert_eq!(
                inspect(root, "org.example:absent:1.9").await?,
                Artifact::default()
            );
            Ok(())
        })
    }

    #[test]
    fn test_jar_never_falls_back_to_the_main_archive_or_sources() -> Result<()> {
        smol::block_on(async {
            let (root, folder) = repository()?;
            let tests = "org.example:demo:jar:tests:1.9";
            fs::write(
                folder.join("demo-1.9.jar"),
                jar(&[("Main.class", b"")]).await?,
            )?;
            fs::write(
                folder.join("demo-1.9-sources.jar"),
                jar(&[(SOURCE, b"main")]).await?,
            )?;
            assert!(inspect(root.path(), tests).await?.jar.is_none());
            assert!(read_source(root.path(), tests, SOURCE).await.is_err());
            fs::write(
                folder.join("demo-1.9-tests.jar"),
                jar(&[("Test.class", b"")]).await?,
            )?;
            fs::write(
                folder.join("demo-1.9-test-sources.jar"),
                jar(&[(SOURCE, b"test")]).await?,
            )?;
            let artifact = inspect(root.path(), tests).await?;
            assert_eq!(artifact.classes, ["Test"]);
            assert!(artifact.risks.is_empty() && artifact.origins.is_empty());
            assert_eq!(
                artifact,
                inspect(root.path(), "org.example:demo:test-jar:1.9").await?
            );
            assert_eq!(read_source(root.path(), tests, SOURCE).await?, "test");
            Ok(())
        })
    }

    #[test]
    fn upgrades_require_matching_stable_releases_and_real_cache_evidence() -> Result<()> {
        smol::block_on(async {
            let (root, folder) = repository()?;
            let parent = folder.parent().context("artifact folder")?;
            let root = root.path();
            for version in ["1.10", "1.9.0", "1.15", "3.0-RC1", "4.0-SNAPSHOT", "5.0"] {
                fs::create_dir(parent.join(version))?;
            }
            fs::write(parent.join("1.15/demo-1.15.pom"), "<project/>")?;
            fs::write(parent.join("3.0-RC1/demo-3.0-RC1.jar"), jar(&[]).await?)?;
            fs::write(parent.join("5.0/demo-5.0.jar.lastUpdated"), "")?;
            assert!(inspect(root, COORDINATE).await?.upgrade.is_none());
            fs::write(
                parent.join("1.10/demo-1.10.jar"),
                jar(&[("Worker.class", b"")]).await?,
            )?;
            let cached = inspect(root, COORDINATE).await?.upgrade.context("cached")?;
            assert_eq!(cached.version, "1.10");
            assert!(cached.cached && cached.metadata.is_empty());
            let xml = "<metadata><groupId>org.example</groupId><artifactId>demo</artifactId>\
                <versioning><latest>9.0-SNAPSHOT</latest><versions><version>2.0</version>\
                <version>3.0-M1</version><version>3.0-SNAPSHOT</version></versions></versioning></metadata>";
            fs::write(
                parent.join("maven-metadata-wrong.xml"),
                xml.replace("demo", "other"),
            )?;
            fs::write(
                parent.join("maven-metadata-incomplete.xml"),
                xml.trim_end_matches("</metadata>"),
            )?;
            assert_eq!(inspect(root, COORDINATE).await?.upgrade, Some(cached));
            let metadata = "maven-metadata-central.xml";
            fs::write(parent.join(metadata), xml)?;
            let suggested = inspect(root, COORDINATE)
                .await?
                .upgrade
                .context("metadata")?;
            assert_eq!(suggested.version, "2.0");
            assert!(!suggested.cached);
            assert_eq!(suggested.metadata, [metadata]);
            assert!(
                inspect(root, "org.example:demo:jar:tests:1.9")
                    .await?
                    .upgrade
                    .is_none()
            );
            assert!(
                inspect(root, "org.example:demo:1.0-SNAPSHOT")
                    .await?
                    .upgrade
                    .is_none()
            );
            assert_eq!(release("2"), release("2.0.0"));
            assert!(release("1.02").is_none());
            Ok(())
        })
    }

    #[test]
    fn refuses_ambiguous_coordinates_paths_and_oversized_poms() -> Result<()> {
        smol::block_on(async {
            let (root, folder) = repository()?;
            for value in [
                ".:demo:1",
                "org..example:demo:1",
                "org:.:1",
                "org:demo:..",
                "org:demo:jar::1",
                "org:demo:jar:../other:1",
                "org:demo:1/2",
                "org:demo:[1,2)",
                "org:demo:C:\\other",
                "org:demo:1:2:3:4",
            ] {
                assert!(inspect(root.path(), value).await.is_err());
            }
            for entry in [
                "../Test.java",
                "/Test.java",
                "a//Test.java",
                "a\\Test.java",
                "a.class",
            ] {
                assert!(read_source(root.path(), COORDINATE, entry).await.is_err());
            }
            assert!(inspect(Path::new("relative"), COORDINATE).await.is_err());
            assert!(inspect(&folder.join(".."), COORDINATE).await.is_err());
            File::create(folder.join("demo-1.9.pom"))?.set_len(MAX_TEXT + 1)?;
            assert!(read_pom(root.path(), COORDINATE).await.is_err());
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_above_a_repository_and_in_a_module_path() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let actual = root.path().join("real");
        let link = root.path().join("alias");
        let module = actual.join("module");
        fs::create_dir_all(&module)?;
        fs::write(module.join("pom.xml"), "<project/>")?;
        symlink(&actual, &link)?;
        assert!(Directory::root(&link.join("module")).is_err());
        assert!(Directory::root(&link.join("")).is_err());
        assert!(read_module_pom(root.path(), &link.join("module")).is_err());
        assert!(read_module_pom(&link.join("module"), &link.join("module")).is_err());
        symlink(module.join("pom.xml"), actual.join("pom.xml"))?;
        assert!(read_module_pom(root.path(), &actual).is_err());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_temporary_aliases_keep_working() -> Result<()> {
        for alias in ["/var", "/tmp"] {
            assert!(Directory::root(Path::new(alias))?.is_some());
        }
        Ok(())
    }

    #[test]
    fn module_pom_must_be_in_the_reactor_and_outside_reserved_directories() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let reactor = sandbox.path().join("project");
        let module = reactor.join("parent module/sub module");
        fs::create_dir_all(&module)?;
        fs::write(reactor.join("pom.xml"), "<project/>")?;
        fs::write(module.join("pom.xml"), "<project>module</project>")?;
        assert_eq!(read_module_pom(&reactor, &reactor)?, "<project/>");
        assert_eq!(
            read_module_pom(&reactor, &module)?,
            "<project>module</project>"
        );
        assert!(read_module_pom(&reactor, Path::new("relative")).is_err());
        assert!(read_module_pom(&reactor, &module.join("../..")).is_err());
        for directory in [
            ".git",
            ".M2",
            "target",
            ".gradle",
            "node_modules",
            "../project2",
        ] {
            let reserved = reactor.join(directory).join("app");
            fs::create_dir_all(&reserved)?;
            fs::write(reserved.join("pom.xml"), "<project/>")?;
            assert!(read_module_pom(&reactor, &reserved).is_err());
        }
        assert!(read_module_pom(&reactor, &sandbox.path().join("project2/app")).is_err());
        File::create(module.join("pom.xml"))?.set_len(MAX_TEXT + 1)?;
        assert!(read_module_pom(&reactor, &module).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn repo_links_and_replaced_attachments_cannot_redirect_reads() -> Result<()> {
        use std::os::unix::fs::symlink;
        smol::block_on(async {
            let (root, folder) = repository()?;
            let other = tempfile::tempdir()?;
            let external = other.path().join("example.jar");
            fs::write(&external, jar(&[(SOURCE, b"other")]).await?)?;
            let path = folder.join("demo-1.9-sources.jar");
            fs::write(&path, jar(&[(SOURCE, b"original")]).await?)?;
            assert!(inspect(root.path(), COORDINATE).await?.sources.is_some());
            fs::remove_file(&path)?;
            symlink(&external, &path)?;
            assert!(read_source(root.path(), COORDINATE, SOURCE).await.is_err());
            fs::hard_link(&external, folder.join("demo-1.9.pom"))?;
            assert!(read_pom(root.path(), COORDINATE).await.is_err());
            symlink(other.path(), root.path().join("outside"))?;
            assert!(inspect(root.path(), "outside:demo:1").await.is_err());
            assert!(
                inspect(&root.path().join("outside"), COORDINATE)
                    .await
                    .is_err()
            );
            Ok(())
        })
    }

    #[test]
    fn rejects_malformed_archives_and_bounds_actual_source_output() -> Result<()> {
        smol::block_on(async {
            let (root, folder) = repository()?;
            let path = folder.join("demo-1.9-sources.jar");
            let root = root.path();
            let mut writer = ZipFileWriter::new(Vec::new());
            writer
                .write_entry_whole(
                    ZipEntryBuilder::new(SOURCE.into(), Compression::Stored)
                        .external_file_attribute(0o120777 << 16),
                    b"target",
                )
                .await?;
            for bytes in [
                writer.close().await?,
                jar(&[("../Test.java", b"")]).await?,
                jar(&[(SOURCE, b"1"), (SOURCE, b"2")]).await?,
            ] {
                fs::write(&path, bytes)?;
                assert!(inspect(root, COORDINATE).await.is_err());
            }
            let mut bytes = jar(&[(SOURCE, b"some source")]).await?;
            let entry = bytes
                .windows(4)
                .position(|window| window == b"PK\x01\x02")
                .context("header")?;
            bytes[entry + 16] ^= 1;
            fs::write(&path, &bytes)?;
            assert!(read_source(root, COORDINATE, SOURCE).await.is_err());
            bytes[entry + 16] ^= 1;
            bytes[entry + 24..entry + 28].copy_from_slice(&1u32.to_le_bytes());
            fs::write(&path, bytes)?;
            assert!(read_source(root, COORDINATE, SOURCE).await.is_err());
            let contents = vec![b'x'; MAX_TEXT as usize + 1];
            fs::write(&path, jar(&[(SOURCE, &contents)]).await?)?;
            assert!(read_source(root, COORDINATE, SOURCE).await.is_err());
            File::create(&path)?.set_len(MAX_JAR + 1)?;
            assert!(inspect(root, COORDINATE).await.is_err());
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires the offline T02 Maven repository in target/maven-intelligence"]
    fn actual_commons_lang3_archive_from_offline_fixture() -> Result<()> {
        smol::block_on(async {
            let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .context("workspace root")?
                .join("target/maven-intelligence/fixtures/repository");
            let coordinate = "org.apache.commons:commons-lang3:3.12.0";
            let artifact = inspect(&repository, coordinate).await?;
            assert_eq!(artifact.origins, [Origin::Other("public-central".into())]);
            assert_eq!(artifact.pom_origins, artifact.origins);
            assert!(
                artifact
                    .packages
                    .iter()
                    .any(|name| name == "org.apache.commons.lang3")
            );
            assert!(
                artifact
                    .classes
                    .iter()
                    .any(|name| name == "org.apache.commons.lang3.StringUtils")
            );
            assert!(
                read_pom(&repository, coordinate)
                    .await?
                    .contains("<artifactId>commons-lang3</artifactId>")
            );
            let update = artifact.upgrade.context("cached newer release")?;
            assert_eq!(update.version, "3.17.0");
            assert!(update.cached);
            Ok(())
        })
    }
}
