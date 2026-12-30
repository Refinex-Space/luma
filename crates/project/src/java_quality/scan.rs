use super::*;
use crate::{
    Project, WorktreeId,
    gradle::GradleProject,
    java_project::{JavaImportStatus, JavaProjectSnapshot, generated::Access},
    maven::{MavenModel, MavenStatus},
    trusted_worktrees::TrustedWorktrees,
};
use gpui::App;
use settings::CodeQualitySettingsContent as Config;
use sha2::{Digest, Sha256};
use std::{io::Read as _, path::Component, time::SystemTime};
use util::{paths::SanitizedPath, rel_path::RelPath};
use zeroize::Zeroizing;

const REPORT_LIMIT: usize = 16 * 1024 * 1024;
const MAX_REPORTS: usize = 64;
const LINE_LIMIT: usize = 500_000;
const TOTAL_LIMIT: usize = 128 * 1024 * 1024;
const REPORTS: &[&str] = &[
    "target/spotbugsXml.xml",
    "target/pmd.xml",
    "target/pmd.json",
    "target/checkstyle-result.xml",
    "target/dependency-check-report.json",
    "build/reports/spotbugs/main.xml",
    "build/reports/pmd/main.xml",
    "build/reports/checkstyle/main.xml",
    "build/reports/dependency-check-report.json",
];

#[derive(Clone, Default)]
struct Models {
    maven: Vec<Arc<MavenModel>>,
    gradle: Vec<Arc<GradleProject>>,
    java: Vec<Arc<JavaProjectSnapshot>>,
    roots: BTreeMap<WorktreeId, PathBuf>,
    generated: BTreeSet<PathBuf>,
}

fn same_models<T>(a: &[Arc<T>], b: &[Arc<T>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
}

impl Models {
    fn current(project: &Project, cx: &App) -> Self {
        let mut models = Self {
            generated: project
                .generated_java_directories()
                .map(Path::to_owned)
                .collect(),
            ..Default::default()
        };
        for handle in project.visible_worktrees(cx) {
            let tree = handle.read(cx);
            if !tree.is_local() || tree.is_single_file() {
                continue;
            }
            models
                .roots
                .insert(tree.id(), tree.abs_path().to_path_buf());
            for (_, state) in project.java_projects_for_worktree(tree.id()) {
                if state.status() == &JavaImportStatus::Ready
                    && let Some(snapshot) = state.snapshot()
                {
                    models.java.push(snapshot.clone());
                }
            }
        }
        if let Some(store) = &project.maven {
            for reactor in store.read(cx).roots() {
                if !reactor.stale
                    && matches!(
                        reactor.status,
                        MavenStatus::Ready | MavenStatus::Succeeded | MavenStatus::Running(_)
                    )
                    && let Some(model) = &reactor.model
                {
                    models.maven.push(model.clone());
                }
            }
        }
        models.gradle = project.current_gradle_projects(cx);
        models
    }

    fn matches(&self, other: &Models) -> bool {
        self.roots == other.roots
            && self.generated == other.generated
            && same_models(&self.java, &other.java)
            && same_models(&self.gradle, &other.gradle)
            && same_models(&self.maven, &other.maven)
    }
}

struct Filter {
    config: Config,
    excluded: globset::GlobSet,
}
impl Filter {
    fn new(config: Config) -> Result<Self> {
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in config.exclude.iter().flatten() {
            builder.add(
                globset::Glob::new(pattern)
                    .ok()
                    .context(i18n::t("Check the Code Quality exclusion patterns."))?,
            );
        }
        Ok(Self {
            config,
            excluded: builder.build().ok().context(invalid())?,
        })
    }
    fn accepts(&self, relative: &Path, report: bool) -> bool {
        if self.config.enabled == Some(false) || self.excluded.is_match(relative) {
            return false;
        }
        if report {
            return true;
        }
        relative
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                self.config.languages.as_ref().and_then(|map| map.get(ext)) != Some(&false)
            })
    }
    fn enabled(&self, rule: &str, level: Level) -> bool {
        let minimum = Tool::Sonar.level(self.config.minimum_severity.as_deref().unwrap_or("INFO"));
        self.config.enabled != Some(false)
            && level >= minimum
            && !self
                .config
                .rules
                .as_ref()
                .and_then(|map| map.get(rule))
                .is_some_and(|r| r.enabled == Some(false))
    }
}

fn invalid() -> &'static str {
    i18n::t("Select a local XML or JSON report inside the trusted worktree.")
}
fn changed() -> &'static str {
    i18n::t("Quality inputs changed. Refresh the review.")
}

struct Tree {
    files: worktree::Snapshot,
    access: Access,
    overrides: Vec<(PathBuf, Filter)>,
    visibility: Vec<(Arc<RelPath>, crate::WorktreeSettings)>,
}

pub struct Input {
    models: Models,
    trees: BTreeMap<PathBuf, Tree>,
    settings: Filter,
    dirty: BTreeSet<PathBuf>,
    fs: Arc<dyn fs::Fs>,
}

#[derive(Clone)]
struct CachedReport {
    tool: Tool,
    digest: [u8; 32],
    modified: Option<SystemTime>,
    parsed: Arc<Parsed>,
    stale: BTreeSet<PathBuf>,
}

#[derive(Clone)]
struct Source {
    digest: [u8; 32],
    modified: Option<SystemTime>,
    scanned: bool,
    incomplete: bool,
    lines: Vec<Line>,
    local: Vec<Finding>,
}

#[derive(Default, Clone)]
struct Line {
    width: u32,
    tab: Option<u32>,
    surrogates: Vec<u32>,
}

impl Line {
    fn new(line: &str) -> Self {
        let mut result = Self::default();
        for ch in line.chars() {
            if ch == '\t' && result.tab.is_none() {
                result.tab = Some(result.width);
            }
            if ch.len_utf16() == 2 {
                result.surrogates.push(result.width + 1);
            }
            result.width += ch.len_utf16() as u32;
        }
        result
    }

    fn column(&self, tool: Tool, column: u32) -> Option<u32> {
        let column = column.checked_sub(1)?;
        if column > self.width
            || self.surrogates.binary_search(&column).is_ok()
            || tool == Tool::Checkstyle && self.tab.is_some_and(|tab| column > tab)
        {
            return None;
        }
        Some(column)
    }
}

impl Source {
    fn range(&self, tool: Tool, span: Span) -> Option<([u32; 4], bool)> {
        let row = span.line.checked_sub(1)?;
        let start = self.lines.get(row as usize)?;
        let last = span.end_line.unwrap_or(span.line).checked_sub(1)?;
        let end = self.lines.get(last as usize)?;
        if row > last {
            return None;
        }
        let Some(column) = span.column.and_then(|column| start.column(tool, column)) else {
            return Some(([row, 0, row, 0], true));
        };
        let Some(final_column) = span.end_column.and_then(|column| end.column(tool, column)) else {
            return Some(([row, column, row, column], span.end_column.is_some()));
        };
        ((row, column) <= (last, final_column))
            .then_some(([row, column, last, final_column], false))
    }
}

#[derive(Default)]
pub struct Batch {
    pub report: QualityReport,
    pub changed: Vec<PathBuf>,
    models: Models,
    reports: BTreeMap<PathBuf, CachedReport>,
    files: BTreeMap<PathBuf, Arc<Source>>,
    modules: BTreeMap<PathBuf, String>,
}

impl Batch {
    pub fn current(&self, project: &Project, cx: &App) -> bool {
        project.is_local()
            && !project.is_shared()
            && self.models.matches(&Models::current(project, cx))
    }

    pub fn watches(&self, path: &Path) -> bool {
        self.files.contains_key(path) || self.reports.contains_key(path)
    }

    pub fn module(&self, path: &Path) -> Option<&str> {
        path.ancestors()
            .find_map(|ancestor| self.modules.get(ancestor).map(String::as_str))
    }
}

impl Project {
    pub fn java_quality_input(
        &self,
        user: Config,
        local: Vec<(WorktreeId, Arc<RelPath>, Config)>,
        cx: &mut App,
    ) -> Result<Input> {
        let message = i18n::t("Java quality review requires a trusted local, unshared worktree.");
        ensure!(
            self.is_local() && !self.is_shared() && user.enabled != Some(false),
            "{message}"
        );
        let trust = TrustedWorktrees::try_get_global(cx).context(message)?;
        let models = Models::current(self, cx);
        ensure!(!models.roots.is_empty(), "{message}");
        let mut trees = BTreeMap::new();
        for (id, root) in &models.roots {
            ensure!(
                trust.update(cx, |store, cx| store.can_trust(
                    &self.worktree_store,
                    *id,
                    cx
                )),
                "{message}"
            );
            let handle = self.worktree_for_id(*id, cx).context(message)?;
            let mut overrides = Vec::new();
            for (owner, dir, config) in &local {
                if owner == id {
                    overrides.push((root.join(dir.as_unix_str()), Filter::new(config.clone())?));
                }
            }
            trees.insert(
                root.clone(),
                Tree {
                    files: handle.read(cx).snapshot(),
                    access: Access::new(self, *id, cx).context(message)?,
                    overrides,
                    visibility: crate::symbol_index::directory_policies(*id, cx),
                },
            );
        }
        let dirty = self
            .opened_buffers(cx)
            .iter()
            .filter_map(|handle| {
                let buffer = handle.read(cx);
                (buffer.is_dirty() || buffer.has_conflict())
                    .then(|| buffer.file()?.as_local().map(|file| file.abs_path(cx)))
                    .flatten()
            })
            .collect();
        Ok(Input {
            trees,
            models,
            settings: Filter::new(user)?,
            dirty,
            fs: self.fs().clone(),
        })
    }
}

fn regular_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|component| {
            let Component::Normal(part) = component else {
                return false;
            };
            part.to_str().is_some_and(|name| {
                !private_identifier(name)
                    && !name.starts_with('.')
                    && !name.contains(['\\', ':'])
                    && !name.contains(char::is_control)
                    && !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "node_modules"
                            | "settings.xml"
                            | "settings.json"
                            | "credentials.json"
                            | "auth.json"
                            | "toolchains.xml"
                    )
            })
        })
}

fn is_input(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    name.ends_with(".java")
        || matches!(name, "pom.xml" | "build.gradle" | "build.gradle.kts")
        || (name.starts_with("application.")
            || name.starts_with("application-")
            || name.starts_with("bootstrap.")
            || name.starts_with("bootstrap-"))
            && matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("yml" | "yaml" | "properties")
            )
}

impl Input {
    /// Validate a configured name before a worktree is available. The scan
    /// still checks ownership, access, conflicts and the file on disk.
    pub fn valid_report_path(relative: &Path) -> bool {
        regular_relative(relative)
            && matches!(
                relative
                    .extension()
                    .and_then(|extension| extension.to_str()),
                Some("xml" | "json")
            )
    }

    fn tree(&self, path: &Path) -> Option<(&Path, &Tree)> {
        path.ancestors().find_map(|parent| {
            self.trees
                .get_key_value(parent)
                .map(|(root, tree)| (root.as_path(), tree))
        })
    }
    fn filter(&self, path: &Path) -> &Filter {
        self.tree(path)
            .and_then(|(_, tree)| {
                tree.overrides
                    .iter()
                    .filter(|(dir, _)| path.starts_with(dir))
                    .max_by_key(|(dir, _)| dir.components().count())
            })
            .map(|(_, filter)| filter)
            .unwrap_or(&self.settings)
    }
    fn permitted(&self, path: &Path, report: bool) -> bool {
        let Some((root, tree)) = self.tree(path) else {
            return false;
        };
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let valid_name = if report {
            Self::valid_report_path(relative)
        } else {
            regular_relative(relative)
        };
        if !valid_name
            || !tree.access.allows(path)
            || self.dirty.contains(path)
            || !self.filter(path).accepts(relative, report)
        {
            return false;
        }
        if report {
            return true;
        }
        let Ok(rel) = RelPath::new(relative, tree.files.path_style()) else {
            return false;
        };
        is_input(path)
            && !self.settings.excluded.is_match(relative)
            && !tree.overrides.iter().any(|(directory, filter)| {
                path.starts_with(directory) && filter.excluded.is_match(relative)
            })
            && tree.visibility.iter().all(|(directory, policy)| {
                !rel.starts_with(directory)
                    || crate::symbol_index::visible_source_settings(policy, &rel, false)
            })
            && !path
                .ancestors()
                .any(|part| self.models.generated.contains(part))
            && !tree.files.is_path_ignored(&rel)
            && tree.files.entry_for_path(&rel).is_some_and(|entry| {
                entry.is_file()
                    && !entry.is_ignored
                    && !entry.is_hidden
                    && !entry.is_fifo
                    && !entry.is_private
                    && !entry.is_external
                    && entry.canonical_path.is_none()
            })
            && !relative.iter().any(|part| match part.to_str() {
                Some("target") => !super::target_is_java_package(relative),
                Some("build" | "dist" | "vendor") => true,
                _ => false,
            })
    }

    pub fn accepts_report(&self, path: &Path) -> bool {
        self.permitted(path, true)
    }

    fn read(
        &self,
        path: &Path,
        limit: usize,
        report: bool,
    ) -> Result<(Zeroizing<Vec<u8>>, Option<SystemTime>)> {
        ensure!(self.permitted(path, report), "{}", invalid());
        let metadata = path.symlink_metadata().ok().context(invalid())?;
        ensure!(
            metadata.is_file()
                && metadata.len() <= limit as u64
                && path
                    .canonicalize()
                    .is_ok_and(|p| SanitizedPath::new(&p).as_path() == path),
            "{}",
            invalid()
        );
        let file = std::fs::File::open(path).ok().context(invalid())?;
        let opened = fs::FileHandle::current_path(&file, &self.fs)
            .ok()
            .context(invalid())?;
        let meta = file.metadata().ok().context(invalid())?;
        ensure!(
            SanitizedPath::new(&opened).as_path() == path
                && meta.is_file()
                && meta.len() <= limit as u64,
            "{}",
            invalid()
        );
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()
            .context(invalid())?;
        ensure!(
            bytes.len() <= limit && bytes.len() as u64 == meta.len(),
            "{}",
            changed()
        );
        Ok((bytes, meta.modified().ok()))
    }
}

fn private_literals(
    content: &str,
    path: &Path,
    module: &str,
    cancel: &AtomicBool,
) -> Result<Vec<Finding>> {
    static NAMES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r#"(?i)\b([a-z0-9_.$-]*(?:password|passwd|api[-_]?key|client[-_]?secret|access[-_]?token|secret[-_]?key|auth[-_]?token))\b\s*[:=]\s*"#,
    ).expect("fixed credential key pattern")
    });
    let mut rows = Vec::new();
    let java = path.extension().is_some_and(|ext| ext == "java");
    for (number, line) in content.lines().enumerate() {
        if number % 128 == 0 {
            check(cancel)?;
        }
        let text = line.trim_start();
        if ["//", "/*", "*", "#", "!"]
            .iter()
            .any(|s| text.starts_with(*s))
        {
            continue;
        }
        for captures in NAMES.captures_iter(line) {
            let (Some(name), Some(value)) = (
                captures.get(1),
                captures
                    .get(0)
                    .and_then(|matched| line.get(matched.end()..)),
            ) else {
                continue;
            };
            let value = value.trim_start();
            let literal = if let Some(quoted) = value
                .strip_prefix('"')
                .or_else(|| (!java).then(|| value.strip_prefix('\'')).flatten())
            {
                let Some((literal, _)) = quoted.split_once(value.chars().next().unwrap_or('"'))
                else {
                    continue;
                };
                literal
            } else if !java {
                value.split_whitespace().next().unwrap_or_default()
            } else {
                continue;
            };
            if literal.len() < 6
                || literal.contains("${")
                || literal.contains("#{")
                || literal.contains("{{")
                || literal.starts_with("ENC(")
                || literal.bytes().all(|b| matches!(b, b'*' | b'x' | b'X'))
                || matches!(
                    literal.to_ascii_lowercase().as_str(),
                    "change_me" | "changeme" | "example" | "redacted" | "placeholder"
                )
            {
                continue;
            }
            let line_number = number as u32;
            let start = line
                .get(..name.start())
                .unwrap_or_default()
                .encode_utf16()
                .count() as u32;
            let end = start + name.as_str().encode_utf16().count() as u32;
            rows.push(Finding {
                category: Category::Privacy,
                level: Level::Critical,
                module: module.to_owned(),
                site: Some(Site {
                    path: path.to_owned(),
                    range: [line_number, start, line_number, end],
                }),
                dependency: None,
                uncertain: true,
                evidence: vec![Evidence::live(
                    Tool::Local,
                    "local:sensitive-literal",
                    "CRITICAL",
                    "",
                    i18n::t("Saved source"),
                    Some("1".into()),
                )],
            });
            if rows.len() > 100 {
                return Ok(rows);
            }
        }
    }
    Ok(rows)
}

fn report_type(bytes: &[u8]) -> Result<Tool> {
    let bytes = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start();
    if bytes.starts_with(b"{") {
        #[derive(serde::Deserialize)]
        struct Format {
            #[serde(rename = "reportSchema")]
            dependency: Option<serde::de::IgnoredAny>,
            #[serde(rename = "pmdVersion")]
            pmd: Option<serde::de::IgnoredAny>,
        }
        let keys: Format = serde_json::from_slice(bytes).ok().context(invalid())?;
        return match (keys.dependency, keys.pmd) {
            (Some(_), None) => Ok(Tool::DependencyCheck),
            (None, Some(_)) => Ok(Tool::Pmd),
            _ => anyhow::bail!("{}", invalid()),
        };
    }
    use quick_xml::{Reader, events::Event};
    let mut xml = Reader::from_reader(bytes);
    loop {
        match xml.read_event().ok().context(invalid())? {
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Text(value) if value.iter().all(u8::is_ascii_whitespace) => {}
            Event::Start(tag) | Event::Empty(tag) => {
                return match tag.local_name().as_ref() {
                    b"BugCollection" => Ok(Tool::SpotBugs),
                    b"pmd" => Ok(Tool::Pmd),
                    b"checkstyle" => Ok(Tool::Checkstyle),
                    _ => anyhow::bail!("{}", invalid()),
                };
            }
            _ => anyhow::bail!("{}", invalid()),
        }
    }
}

fn parse_report(bytes: &[u8], cancel: &AtomicBool) -> Result<(Tool, Parsed)> {
    check(cancel)?;
    let tool = report_type(bytes)?;
    let mut parsed = if tool == Tool::DependencyCheck {
        dependencies::parse(bytes, cancel)?
    } else {
        reports::parse(tool, bytes, cancel)?
    };
    parsed.version = parsed.version.filter(|v| release(v));
    for issue in &mut parsed.issues {
        check(cancel)?;
        if !identifier(&issue.rule) {
            issue.rule = "unknown".into();
            parsed.incomplete = true;
        }
        if !identifier(&issue.level) {
            issue.level = "UNKNOWN".into();
            parsed.incomplete = true;
        }
        let privacy = category(tool, &issue.rule) == Category::Privacy;
        if privacy {
            issue.message = i18n::t("Potential sensitive literal. Value withheld.").into();
            issue.suggestion = None;
            issue.detail.clear();
        } else {
            issue.message = safe_message(&issue.message);
            issue.suggestion = issue.suggestion.as_deref().map(safe_message);
            issue.detail = issue
                .detail
                .iter()
                .take(32)
                .map(|v| safe_message(v))
                .collect();
        }
    }
    Ok((tool, parsed))
}

fn module_directory(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|dir| dir.ends_with("target") || dir.ends_with("build"))
        .and_then(Path::parent)
}

fn source_path(
    path: &Path,
    root: &Path,
    report: &Path,
    files: &BTreeMap<PathBuf, Arc<Source>>,
    names: &BTreeMap<String, Vec<PathBuf>>,
) -> Option<PathBuf> {
    if !path.extension().is_some_and(|ext| ext == "java") {
        return None;
    }
    if path.is_absolute() {
        return (path.starts_with(root) && files.contains_key(path)).then(|| path.to_owned());
    }
    let relative = path.to_str()?.replace('\\', "/");
    let path = Path::new(&relative);
    if !regular_relative(path) {
        return None;
    }
    let base = module_directory(report)
        .filter(|dir| dir.starts_with(root))
        .unwrap_or(root);
    let local = base.join(path);
    if files.contains_key(&local) {
        return Some(local);
    }
    let candidates = names.get(path.file_name()?.to_str()?)?;
    let mut matches = candidates
        .iter()
        .filter(|file| file.starts_with(base) && file.ends_with(path));
    let first = matches.next()?;
    matches.next().is_none().then(|| first.clone())
}

impl Batch {
    fn remember_modules(&mut self) {
        for root in self.models.roots.values() {
            self.modules.insert(
                root.clone(),
                root.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        for model in &self.models.java {
            for module in model.modules() {
                if let Some(name) = &module.name {
                    self.modules.insert(module.directory.clone(), name.clone());
                }
            }
        }
        for model in &self.models.maven {
            for module in &model.modules {
                if let Some(path) = module.directory() {
                    self.modules
                        .insert(path.to_owned(), module.artifact_id.clone());
                }
            }
        }
        for build in &self.models.gradle {
            for module in &build.modules {
                self.modules
                    .insert(module.directory.clone(), module.path.clone());
            }
        }
    }

    fn add(&mut self, finding: Finding) {
        if self.report.findings.len() < MAX_ISSUES {
            self.report.findings.push(finding);
        } else {
            self.report.omitted += 1;
        }
    }
}

impl Input {
    fn paths(&self, batch: &mut Batch, cancel: &AtomicBool) -> Result<BTreeSet<PathBuf>> {
        let limit = self.settings.config.max_files.unwrap_or(500).clamp(1, 5000) as usize;
        let mut paths = BTreeSet::new();
        let mut counts = BTreeMap::new();
        for tree in self.trees.values() {
            for entry in tree.files.files(false, 0) {
                check(cancel)?;
                if paths.len() >= limit {
                    batch.report.omitted += 1;
                    return Ok(paths);
                }
                let path = tree.files.absolutize(&entry.path);
                if !self.permitted(&path, false) {
                    continue;
                }
                let filter = self.filter(&path);
                let count = counts.entry(tree.files.id()).or_insert(0usize);
                if *count >= filter.config.max_files.unwrap_or(500).clamp(1, 5000) as usize {
                    batch.report.omitted += 1;
                    continue;
                }
                if path.ends_with("pom.xml")
                    || path.ends_with("build.gradle")
                    || path.ends_with("build.gradle.kts")
                {
                    if let Some(dir) = path.parent() {
                        batch.modules.entry(dir.to_path_buf()).or_insert_with(|| {
                            dir.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        });
                    }
                }
                paths.insert(path);
                *count += 1;
            }
        }
        Ok(paths)
    }

    fn reports(
        &self,
        batch: &mut Batch,
        requested: &BTreeSet<PathBuf>,
        discover: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<PathBuf>> {
        let mut discovered = BTreeSet::new();
        let mut configured = BTreeSet::new();
        if discover {
            for directory in batch.modules.keys() {
                check(cancel)?;
                let Some((root, _)) = self.tree(directory) else {
                    continue;
                };
                let options = &self.filter(directory).config;
                if let Some(names) = &options.java_reports {
                    // A worktree-relative list can be inherited by hundreds of modules.
                    let bounded = names.get(..MAX_REPORTS).unwrap_or(names);
                    if !configured.insert((root, bounded)) {
                        continue;
                    }
                    batch.report.omitted += names.len() - bounded.len();
                    for name in bounded {
                        let relative = Path::new(name);
                        let path = root.join(relative);
                        if regular_relative(relative)
                            && self.tree(&path).is_some_and(|(owner, _)| owner == root)
                            && self.permitted(&path, true)
                        {
                            discovered.insert(path);
                        } else {
                            batch.report.omitted += 1;
                        }
                    }
                } else {
                    for name in REPORTS {
                        let path = directory.join(name);
                        if self.tree(&path).is_some_and(|(owner, _)| owner == root)
                            && self.permitted(&path, true)
                            && path.symlink_metadata().is_ok()
                        {
                            discovered.insert(path);
                        }
                    }
                }
                if discovered.len() > MAX_REPORTS {
                    break;
                }
            }
        }
        // The per-workspace count and byte budgets must favor manual imports.
        discovered.retain(|path| !requested.contains(path));
        let paths = requested
            .iter()
            .chain(&discovered)
            .take(MAX_REPORTS)
            .cloned()
            .collect::<Vec<_>>();
        batch.report.omitted += requested.len() + discovered.len() - paths.len();
        Ok(paths)
    }

    pub fn run(
        self,
        previous: Option<&Batch>,
        requested: &BTreeSet<PathBuf>,
        discover: bool,
        scan: bool,
        cancel: &AtomicBool,
    ) -> Result<Batch> {
        check(cancel)?;
        let mut batch = Batch {
            models: self.models.clone(),
            ..Default::default()
        };
        batch.remember_modules();
        let paths = self.paths(&mut batch, cancel)?;
        let mut remaining = TOTAL_LIMIT;
        let mut lines_left = LINE_LIMIT;
        let mut issues_left = MAX_ISSUES;
        for path in paths {
            check(cancel)?;
            let options = &self.filter(&path).config;
            let limit = options.max_file_kb.unwrap_or(1024).clamp(1, 8192) as usize * 1024;
            let Ok((bytes, modified)) = self.read(&path, limit.min(remaining), false) else {
                batch.report.omitted += 1;
                continue;
            };
            remaining -= bytes.len();
            let digest: [u8; 32] = Sha256::digest(&*bytes).into();
            let old = previous
                .and_then(|old| old.files.get(&path))
                .filter(|file| {
                    file.digest == digest && file.modified == modified && (!scan || file.scanned)
                });
            if let Some(old) = old {
                if old.lines.len() > lines_left || old.local.len() > issues_left {
                    batch.report.omitted += 1;
                    continue;
                }
                if old.incomplete {
                    batch.report.omitted += 1;
                }
                lines_left -= old.lines.len();
                issues_left -= old.local.len();
                batch.files.insert(path.clone(), old.clone());
                batch.report.reused += 1;
            } else {
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    batch.report.omitted += 1;
                    continue;
                };
                let count = text.lines().take(100_001).count();
                if count > 100_000 || count > lines_left {
                    batch.report.omitted += 1;
                    continue;
                }
                lines_left -= count;
                if path.extension().is_some_and(|ext| ext == "java") {
                    batch.changed.push(path.clone());
                }
                let mut local = if scan
                    && options.java_sensitive_literals != Some(false)
                    && self
                        .filter(&path)
                        .enabled("local:sensitive-literal", Level::Critical)
                    && !path.ends_with("pom.xml")
                {
                    private_literals(text, &path, batch.module(&path).unwrap_or_default(), cancel)?
                } else {
                    Vec::new()
                };
                if local.len() > issues_left {
                    // Do not cache an incomplete prefix as a complete scan.
                    batch.report.omitted += 1;
                    continue;
                }
                let incomplete = local.len() > 100;
                if incomplete {
                    batch.report.omitted += 1;
                    local.truncate(100);
                }
                issues_left -= local.len();
                let mut lines = Vec::with_capacity(count);
                lines.extend(text.lines().map(Line::new));
                batch.files.insert(
                    path.clone(),
                    Arc::new(Source {
                        digest,
                        modified,
                        scanned: scan,
                        incomplete,
                        lines,
                        local,
                    }),
                );
            }
        }
        batch.report.files = batch.files.len();
        if scan {
            batch.report.findings = batch
                .files
                .values()
                .flat_map(|file| file.local.iter().cloned())
                .take(MAX_ISSUES)
                .collect();
        }
        let paths = self.reports(&mut batch, requested, discover, cancel)?;
        let mut issue_count = 0usize;
        for path in paths {
            check(cancel)?;
            let cached = (|| -> Result<_> {
                let (bytes, modified) = self.read(&path, REPORT_LIMIT.min(remaining), true)?;
                remaining -= bytes.len();
                let digest = Sha256::digest(&*bytes).into();
                let mut report = if let Some(old) = previous
                    .and_then(|b| b.reports.get(&path))
                    .filter(|old| old.digest == digest && old.modified == modified)
                {
                    old.clone()
                } else {
                    let (tool, parsed) = parse_report(&bytes, cancel)?;
                    CachedReport {
                        tool,
                        digest,
                        modified,
                        parsed: Arc::new(parsed),
                        stale: BTreeSet::new(),
                    }
                };
                if previous
                    .and_then(|b| b.reports.get(&path))
                    .is_some_and(|old| old.digest == digest && old.modified == modified)
                {
                    for (path, file) in &batch.files {
                        if previous
                            .and_then(|b| b.files.get(path))
                            .is_some_and(|old| old.digest != file.digest)
                        {
                            report.stale.insert(path.clone());
                        }
                    }
                }
                Ok(report)
            })();
            match cached {
                Ok(report)
                    if issue_count.saturating_add(report.parsed.issues.len()) <= MAX_ISSUES =>
                {
                    if report.parsed.incomplete {
                        batch.report.omitted += 1;
                    }
                    issue_count += report.parsed.issues.len();
                    batch.reports.insert(path, report);
                }
                _ => {
                    batch.report.omitted += 1;
                    if batch.report.notices.is_empty() {
                        batch.report.notices.push(i18n::t("Some reports could not be read. Check the format, file size and project access.").to_owned());
                    }
                }
            }
        }
        batch.report.reports = batch.reports.len();
        self.resolve(&mut batch, cancel)?;
        check(cancel)?;
        Ok(batch)
    }
}

impl Input {
    fn resolve(&self, batch: &mut Batch, cancel: &AtomicBool) -> Result<()> {
        let mut names = BTreeMap::<String, Vec<PathBuf>>::new();
        for path in batch.files.keys() {
            if let Some(name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|s| s.ends_with(".java"))
            {
                names.entry(name.to_owned()).or_default().push(path.clone());
            }
        }
        let reports = std::mem::take(&mut batch.reports);
        let bindings = dependencies::index(
            reports.values().flat_map(|r| {
                r.parsed
                    .issues
                    .iter()
                    .filter_map(|issue| issue.dependency.as_ref())
            }),
            &self.models.maven,
            &self.models.gradle,
            cancel,
        )?;
        let mut room = MAX_ISSUES;
        for (path, report) in &reports {
            let Some((root, _)) = self.tree(path) else {
                continue;
            };
            for issue in &report.parsed.issues {
                check(cancel)?;
                if room == 0 {
                    batch.report.omitted += 1;
                    break;
                }
                let tool = report.tool;
                let rule = format!("{}:{}", tool.prefix(), issue.rule);
                let level = tool.level(&issue.level);
                let kind = category(tool, &rule);
                let proof = |scope: String| Evidence {
                    tool,
                    version: report.parsed.version.clone(),
                    rule: rule.clone(),
                    original_level: issue.level.clone(),
                    level,
                    message: issue.message.clone(),
                    detail: issue.detail.clone(),
                    suggestion: issue.suggestion.clone().or_else(|| suggestion(kind)),
                    scope,
                    report: Some(path.clone()),
                };
                if tool == Tool::DependencyCheck {
                    let dependency = issue.dependency.as_ref().map(Coordinate::display);
                    let candidates = issue
                        .dependency
                        .as_ref()
                        .and_then(|id| bindings.get(id))
                        .into_iter()
                        .flatten()
                        .filter(|binding| {
                            binding.module.starts_with(root)
                                && self
                                    .tree(&binding.module)
                                    .is_some_and(|(base, _)| base == root)
                        })
                        .filter(|binding| {
                            module_directory(path)
                                .filter(|dir| dir.starts_with(root))
                                .is_none_or(|dir| binding.module.starts_with(dir))
                        })
                        .take(65)
                        .collect::<Vec<_>>();
                    if candidates.is_empty() {
                        if self.filter(path).enabled(&rule, level) {
                            batch.add(Finding {
                                level,
                                category: kind,
                                module: batch.module(path).unwrap_or_default().into(),
                                site: None,
                                dependency,
                                evidence: vec![proof(
                                    i18n::t("No matching resolved dependency").into(),
                                )],
                                uncertain: true,
                            });
                        }
                        room -= 1;
                    } else {
                        if candidates.len() > 64 {
                            batch.report.omitted += candidates.len() - 64;
                        }
                        for binding in candidates.iter().take(64) {
                            if room == 0 {
                                batch.report.omitted += 1;
                                break;
                            }
                            room -= 1;
                            if !self.filter(&binding.module).enabled(&rule, level) {
                                continue;
                            }
                            let site = binding.file.as_deref().and_then(|file| {
                                let source = batch.files.get(file)?;
                                if self.tree(file).is_none_or(|(owner, _)| owner != root)
                                    || report.stale.contains(file)
                                {
                                    return None;
                                }
                                let row = binding.line.unwrap_or(1).checked_sub(1)?;
                                source.lines.get(row as usize)?;
                                Some(Site {
                                    path: file.into(),
                                    range: [row, 0, row, 0],
                                })
                            });
                            let relation = if binding.direct {
                                i18n::t("Direct dependency")
                            } else {
                                i18n::t("Transitive dependency")
                            };
                            let scope = format!("{} · {}", relation, safe_message(&binding.scope));
                            batch.add(Finding {
                                level,
                                category: kind,
                                module: batch.module(&binding.module).unwrap_or_default().into(),
                                uncertain: site.is_none()
                                    || binding.line.is_none()
                                    || candidates.len() > 1,
                                site,
                                dependency: dependency.clone(),
                                evidence: vec![proof(scope)],
                            });
                        }
                    }
                    continue;
                }
                room -= 1;
                let Some(file) = issue
                    .file
                    .as_ref()
                    .and_then(|file| source_path(file, root, path, &batch.files, &names))
                    .filter(|file| self.tree(file).is_some_and(|(owner, _)| owner == root))
                else {
                    batch.report.omitted += 1;
                    continue;
                };
                if !self.filter(&file).enabled(&rule, level) {
                    continue;
                }
                let source = batch.files.get(&file).context(changed())?;
                let stale = report.stale.contains(&file)
                    || source
                        .modified
                        .zip(report.modified)
                        .is_some_and(|(src, report)| src > report);
                let range = issue.span.and_then(|span| source.range(tool, span));
                let scope = if stale {
                    i18n::t("Source changed since this report")
                } else {
                    i18n::t("Local build report")
                };
                let mut evidence = proof(scope.to_owned());
                if let Some(span) = issue.span {
                    let start = span.column.map_or_else(
                        || span.line.to_string(),
                        |column| format!("{}:{column}", span.line),
                    );
                    let last = span.end_line.unwrap_or(span.line);
                    evidence.detail.push(match span.end_column {
                        Some(column) => format!("{start}–{last}:{column}"),
                        None if last > span.line => format!("{start}–{last}"),
                        None => start,
                    });
                }
                let uncertain = stale || range.is_none_or(|(_, imprecise)| imprecise);
                let site = if stale {
                    None
                } else {
                    range.map(|(range, _)| Site {
                        path: file.clone(),
                        range,
                    })
                };
                if site.is_none() {
                    evidence.detail.push(
                        file.strip_prefix(root)
                            .unwrap_or(&file)
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                batch.add(Finding {
                    level,
                    category: kind,
                    module: batch.module(&file).unwrap_or_default().into(),
                    site,
                    dependency: None,
                    evidence: vec![evidence],
                    uncertain,
                });
            }
        }
        batch.reports = reports;
        self.plugins(batch, cancel)?;
        Ok(())
    }

    fn plugins(&self, batch: &mut Batch, cancel: &AtomicBool) -> Result<()> {
        for model in &self.models.maven {
            for module in &model.modules {
                check(cancel)?;
                let Some(dir) = module.directory() else {
                    continue;
                };
                let path = dir.join("pom.xml");
                if !batch.files.contains_key(&path) {
                    continue;
                }
                for plugin in &module.plugins {
                    let mut parts = plugin.coordinate.split(':');
                    let Some((group, artifact)) = parts.next().zip(parts.next()) else {
                        continue;
                    };
                    let tool = match (group, artifact) {
                        ("com.github.spotbugs", "spotbugs-maven-plugin") => Tool::SpotBugs,
                        ("org.apache.maven.plugins", "maven-pmd-plugin") => Tool::Pmd,
                        ("org.apache.maven.plugins", "maven-checkstyle-plugin") => Tool::Checkstyle,
                        ("org.owasp", "dependency-check-maven") => Tool::DependencyCheck,
                        _ => continue,
                    };
                    let version = parts.next().filter(|name| identifier(name));
                    let pinned = version.is_some_and(|version| {
                        version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                            && !version.ends_with("SNAPSHOT")
                    });
                    let rule = if pinned {
                        "local:maven-quality-plugin"
                    } else {
                        "local:maven-plugin-version"
                    };
                    let level = if pinned { Level::Info } else { Level::Major };
                    if !self.filter(&path).enabled(rule, level) {
                        continue;
                    }
                    let message = if pinned {
                        i18n::t("Quality plugin declared in the effective Maven model.")
                    } else {
                        i18n::t("Check the quality plugin version in the effective Maven model.")
                    };
                    let goals = plugin
                        .goals
                        .iter()
                        .filter(|s| identifier(s))
                        .take(30)
                        .cloned()
                        .collect::<Vec<_>>();
                    batch.add(Finding {
                        level,
                        category: Category::Configuration,
                        module: module.artifact_id.clone(),
                        site: Some(Site {
                            path: path.clone(),
                            range: [0; 4],
                        }),
                        dependency: None,
                        uncertain: true,
                        evidence: vec![Evidence {
                            tool: Tool::Local,
                            version: Some("1".into()),
                            rule: rule.into(),
                            level,
                            original_level: format!("{level:?}"),
                            message: message.into(),
                            detail: vec![
                                format!("{group}:{artifact}:{}", version.unwrap_or("?")),
                                goals.join(", "),
                            ],
                            suggestion: suggestion(Category::Configuration),
                            scope: tool.label().into(),
                            report: None,
                        }],
                    });
                }
            }
        }
        Ok(())
    }
}

impl Batch {
    pub fn imported(&self) -> impl Iterator<Item = &PathBuf> {
        self.reports.keys()
    }

    pub fn sources(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.keys()
    }
    pub fn unchanged(&self, path: &Path, bytes: &[u8]) -> bool {
        self.files
            .get(path)
            .is_some_and(|record| <[u8; 32]>::from(Sha256::digest(bytes)) == record.digest)
    }
    pub fn validate_reports(&self, input: &Input) -> Result<()> {
        ensure!(self.models.matches(&input.models), "{}", changed());
        for (path, report) in &self.reports {
            let (bytes, modified) = input.read(path, REPORT_LIMIT, true)?;
            ensure!(
                modified == report.modified
                    && <[u8; 32]>::from(Sha256::digest(&*bytes)) == report.digest,
                "{}",
                changed()
            );
        }
        Ok(())
    }

    pub fn validate_all(&self, input: &Input) -> Result<()> {
        self.validate_reports(input)?;
        for path in self.files.keys() {
            let (bytes, _) = input.read(path, 8 * 1024 * 1024, false)?;
            ensure!(self.unchanged(path, &bytes), "{}", changed());
        }
        Ok(())
    }

    pub fn validate(&self, input: &Input, site: &Site) -> Result<()> {
        self.validate_reports(input)?;
        ensure!(self.models.matches(&input.models), "{}", changed());
        let (bytes, _) = input.read(&site.path, 8 * 1024 * 1024, false)?;
        ensure!(self.unchanged(&site.path, &bytes), "{}", changed());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn java_quality_package_checks_follow_nested_visibility_and_user_exclusions(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::trusted_worktrees::{self, PathTrust};
        use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
        use util::rel_path::rel_path;

        let root = Path::new(util::path!("/modules"));
        let fs = fs::FakeFs::new(cx.executor());
        let package = "app/src/org/example/target";
        let visible = root.join(package).join("Visible.java");
        let hidden = root.join(package).join("Hidden.java");
        fs.insert_tree(
            root.join(package).as_path(),
            serde_json::json!({"Visible.java": "", "Hidden.java": ""}),
        )
        .await;
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .find_project_path(&visible, cx)
                .expect("package")
                .worktree_id
        });
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        let directory: Arc<RelPath> = rel_path("app").into();
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_local_settings(
                    tree,
                    LocalSettingsPath::InWorktree(directory.clone()),
                    LocalSettingsKind::Settings,
                    Some(r#"{"private_files":["**/Hidden.java"]}"#),
                    cx,
                )
                .expect("local visibility");
        });
        let input = |user: Config, cx: &mut gpui::TestAppContext| {
            project
                .update(cx, |project, cx| {
                    let local = Config {
                        exclude: Some(vec!["**/Other.java".into()]),
                        ..Default::default()
                    };
                    project.java_quality_input(user, vec![(tree, directory.clone(), local)], cx)
                })
                .expect("scope")
        };
        let before = input(Config::default(), cx);
        assert!(!before.permitted(&visible, false));
        assert!(
            before
                .tree(&visible)
                .expect("tree")
                .1
                .files
                .deferred_scan_dir_count()
                > 0
        );
        let discovery = cx.update(|cx| {
            crate::symbol_index::prepare_inspection_sources(&project, |_, _, _| true, cx)
        });
        assert!(discovery.await.expect("load deferred package"));
        let mut unrestricted = input(Config::default(), cx);
        assert!(unrestricted.permitted(&visible, false));
        assert!(!unrestricted.permitted(&hidden, false));
        unrestricted.models.generated.insert(root.join(package));
        assert!(!unrestricted.permitted(&visible, false));
        let user = Config {
            exclude: Some(vec!["**/target/**".into()]),
            ..Default::default()
        };
        assert!(!input(user, cx).permitted(&visible, false));
    }

    #[test]
    fn analyzer_metadata_cannot_smuggle_sensitive_fragments_into_the_summary() -> Result<()> {
        let marker = ["ghp", &"xy12".repeat(8)].join("_");
        let bytes = format!(
            r#"<checkstyle version="{marker}"><file name="src/main/java/Example.java"><error line="1" severity="warning" message="ok" source="{marker}"/></file></checkstyle>"#
        );
        if let Ok((_, parsed)) = parse_report(bytes.as_bytes(), &AtomicBool::new(false)) {
            assert!(!format!("{parsed:?}").contains(&marker));
        }
        assert!(!identifier(&marker));
        assert!(identifier("ES_COMPARING_PARAMETER_STRING_WITH_EQ"));
        assert!(identifier(
            "com.puppycrawl.tools.checkstyle.checks.coding.StringLiteralEqualityCheck"
        ));
        Ok(())
    }
    #[test]
    fn analyzer_files_cannot_bind_java_diagnostics_to_a_configuration_file() {
        let root = std::env::temp_dir();
        let source = Source {
            digest: [0; 32],
            modified: None,
            scanned: false,
            incomplete: false,
            local: vec![],
            lines: vec![],
        };
        let files = BTreeMap::from([(root.join("pom.xml"), Arc::new(source))]);
        assert!(
            source_path(
                Path::new("pom.xml"),
                &root,
                &root.join("pmd.xml"),
                &files,
                &BTreeMap::new()
            )
            .is_none()
        );
    }
    #[gpui::test]
    async fn explicit_reports_take_priority_and_configuration_overflow_is_visible(
        cx: &mut gpui::TestAppContext,
    ) {
        let workspace = tempfile::tempdir().expect("temp");
        let root = workspace.path().canonicalize().expect("root");
        let manual = root.join("z-manual.xml");
        let reports = (0..65)
            .map(|index| format!("a-{index}.xml"))
            .collect::<Vec<_>>();
        for path in reports
            .iter()
            .map(|name| root.join(name))
            .chain([manual.clone()])
        {
            std::fs::write(path, "<pmd version=\"7.7.0\"/>").expect("report");
        }
        let project = super::super::tests::local(&root, cx).await;
        let config = Config {
            java_reports: Some(reports),
            ..Default::default()
        };
        let input = project
            .update(cx, |project, cx| {
                project.java_quality_input(config, Vec::new(), cx)
            })
            .expect("input");
        let mut batch = Batch::default();
        batch.modules.insert(root, "fixture".into());
        let cancel = AtomicBool::new(false);
        let selected = input
            .reports(&mut batch, &BTreeSet::from([manual.clone()]), true, &cancel)
            .expect("selected");
        assert_eq!(selected.len(), 64);
        assert_eq!(selected.first(), Some(&manual));
        assert_eq!(batch.report.omitted, 2);
        let mut automatic = Batch {
            modules: batch.modules,
            ..Default::default()
        };
        let paths = input
            .reports(&mut automatic, &BTreeSet::new(), true, &cancel)
            .expect("automatic");
        assert_eq!(paths.len(), 64);
        assert_eq!(automatic.report.omitted, 1);
    }

    #[gpui::test]
    async fn configured_reports_cannot_cross_a_nested_root(cx: &mut gpui::TestAppContext) {
        let workspace = tempfile::tempdir().expect("temp");
        let root = workspace.path().canonicalize().expect("root");
        let inner = root.join("nested");
        std::fs::create_dir(&inner).expect("nested");
        let report = inner.join("pmd.xml");
        std::fs::write(&report, "<pmd version=\"7.7.0\"/>").expect("report");
        let project = super::super::tests::local(&root, cx).await;
        let config = Config {
            java_reports: Some(vec!["nested/pmd.xml".into()]),
            ..Default::default()
        };
        let mut input = project
            .update(cx, |p, cx| p.java_quality_input(config, Vec::new(), cx))
            .expect("input");
        let parent = input.trees.get(&root).expect("root");
        let nested = Tree {
            files: parent.files.clone(),
            access: parent.access.clone(),
            visibility: parent.visibility.clone(),
            overrides: vec![(
                inner.clone(),
                Filter::new(Config {
                    java_reports: Some(vec![]),
                    ..Default::default()
                })
                .expect("rule"),
            )],
        };
        input.trees.insert(inner.clone(), nested);
        let mut batch = Batch::default();
        batch.modules.insert(root, "outer".into());
        batch.modules.insert(inner, "inner".into());
        let cancel = AtomicBool::new(false);
        let automatic = input
            .reports(&mut batch, &BTreeSet::new(), true, &cancel)
            .expect("paths");
        assert!(automatic.is_empty());
        let selected = BTreeSet::from([report]);
        assert_eq!(
            input
                .reports(&mut batch, &selected, true, &cancel)
                .expect("manual"),
            selected.into_iter().collect::<Vec<_>>()
        );
    }

    #[gpui::test]
    async fn maven_quality_plugins_and_advisories_resolve_to_their_own_modules(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::maven::{MavenDependency, MavenModule, MavenPlugin};
        let workspace = tempfile::tempdir().expect("temp");
        let root = workspace.path().canonicalize().expect("root");
        let pom = root.join("pom.xml");
        std::fs::write(&pom, "<project>\n<dependencies/>\n</project>\n").expect("pom");
        std::fs::create_dir(root.join("target")).expect("target");
        let report = root.join("target/dependency-check-report.json");
        std::fs::write(&report,include_bytes!("../../../../tooling/code_quality/fixtures/dependencies/dependency-check-report.json")).expect("report");
        let project = super::super::tests::local(&root, cx).await;
        let capture = |cx: &mut gpui::TestAppContext, version: &str| {
            let mut input = project
                .update(cx, |p, cx| {
                    p.java_quality_input(Config::default(), Vec::new(), cx)
                })
                .expect("input");
            let edge = MavenDependency {
                coordinate: format!("org.example.t19:fixture-lib:{version}"),
                scope: "compile".into(),
                optional: false,
                exclusions: vec![],
                declaration: Some("test:review:1".into()),
                declaration_line: Some(2),
                origin: None,
                origin_line: None,
                children: vec![],
            };
            let module = MavenModule {
                group_id: "test".into(),
                artifact_id: "review".into(),
                version: "1".into(),
                packaging: "jar".into(),
                parent: None,
                modules: vec![],
                repositories: vec![],
                managed: vec![],
                dependencies: vec![edge.clone()],
                tree: vec![edge],
                annotation_processing: vec![],
                plugins: vec![MavenPlugin {
                    coordinate: "org.apache.maven.plugins:maven-pmd-plugin:3.26.0".into(),
                    goals: vec!["check".into()],
                }],
                source_directory: Some(root.join("src/main/java")),
                test_source_directory: None,
                test_output_directory: None,
                resources: Vec::new(),
                test_resources: Vec::new(),
                output_directory: None,
            };
            input.models.maven.push(Arc::new(MavenModel {
                modules: vec![module],
                profiles: vec![],
                graph: None,
            }));
            input
        };
        let cancel = AtomicBool::new(false);
        let batch = capture(cx, "1.2.3")
            .run(None, &BTreeSet::new(), true, true, &cancel)
            .expect("review");
        let issue = batch
            .report
            .findings
            .iter()
            .find(|f| f.category == Category::Dependency)
            .expect("advisory");
        assert_eq!(
            issue.site,
            Some(Site {
                path: pom,
                range: [1, 0, 1, 0]
            })
        );
        assert!(
            batch
                .report
                .findings
                .iter()
                .any(|f| f.category == Category::Configuration
                    && f.evidence.iter().any(|ev| ev
                        .detail
                        .iter()
                        .any(|d| d.contains("maven-pmd-plugin:3.26.0"))))
        );
        let next = capture(cx, "2.0.0")
            .run(Some(&batch), &BTreeSet::new(), true, true, &cancel)
            .expect("new model");
        let report = next
            .report
            .findings
            .iter()
            .find(|f| f.category == Category::Dependency)
            .expect("unmatched");
        assert!(report.site.is_none() && report.uncertain);
    }

    #[test]
    fn uncertain_columns_use_the_line_and_never_split_a_surrogate_pair() {
        let line = Line::new("x\t🌍token");
        assert_eq!(line.column(Tool::Checkstyle, 9), None);
        assert_eq!(line.column(Tool::Pmd, 4), None);
        assert_eq!(line.column(Tool::Pmd, 5), Some(4));
    }
}
