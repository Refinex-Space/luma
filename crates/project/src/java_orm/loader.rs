use super::*;
use crate::{
    java_project::{JavaImportStatus, JavaPathKind, JavaRootKind, generated::Access},
    java_runtime,
    trusted_worktrees::TrustedWorktrees,
};
use anyhow::{Context as _, Result, ensure};
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Context, Task};
use sha2::{Digest, Sha256};
use std::{
    io::{Read as _, Seek as _},
    sync::atomic::{AtomicBool, Ordering},
};
use util::{paths::SanitizedPath, rel_path::RelPath};

const MAX_FILES: usize = 4096;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILE: usize = 2 * 1024 * 1024;

type InputFilter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

struct Report {
    jdk: java_runtime::JdkInstallation,
    inputs: [u8; 32],
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Reader {
    // Share one in-flight analysis per project. The bounded wire reply is
    // smaller than a second graph of types, members and query strings.
    latest: async_lock::Mutex<Option<Report>>,
    #[cfg(all(test, target_os = "macos"))]
    pub(super) launches: std::sync::atomic::AtomicUsize,
}

impl State {
    fn reader(&mut self, scope: &Scope) -> Arc<Reader> {
        // A context request has its own input filter and lifetime. Do not
        // give it a handle to the local editor's analysis.
        if scope.filter.is_some() {
            return Arc::default();
        }
        let model = Arc::downgrade(&scope.model);
        if let Some(compilation) = &self.compilation
            && compilation.tree == scope.tree
            && compilation.server == scope.server
            && compilation.model.ptr_eq(&model)
        {
            return compilation.reader.clone();
        }
        let reader = Arc::<Reader>::default();
        self.compilation = Some(Compilation {
            tree: scope.tree,
            server: scope.server,
            model,
            reader: reader.clone(),
        });
        reader
    }
}

fn compiler_inputs(request: &[u8], libraries: &[Vec<u8>]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for bytes in std::iter::once(request).chain(libraries.iter().map(Vec::as_slice)) {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    digest.finalize().into()
}

impl Reader {
    async fn analyze(
        &self,
        scope: &Scope,
        request: Vec<u8>,
        libraries: Vec<Vec<u8>>,
        executor: &gpui::BackgroundExecutor,
    ) -> Result<Reply> {
        let parse = |bytes: &[u8]| {
            serde_json::from_slice::<Reply>(bytes)
                .ok()
                .context("Invalid Java persistence report")
        };
        let inputs = compiler_inputs(&request, &libraries);
        let mut latest = self.latest.lock().await;
        let stale = i18n::t("The persistence model changed. Refresh to continue.");
        ensure!(!scope.cancel.load(Ordering::Acquire), "{stale}");
        let jdk = crate::jvm::persistence_jdk(&scope.jdks, &scope.roots)?;
        if let Some(report) = &*latest
            && report.jdk == jdk
            && report.inputs == inputs
        {
            return parse(&report.bytes);
        }
        #[cfg(all(test, target_os = "macos"))]
        self.launches.fetch_add(1, Ordering::Relaxed);
        let bytes =
            crate::jvm::read_persistence(&jdk, request, libraries, &scope.cancel, executor).await?;
        let reply = parse(&bytes)?;
        ensure!(!scope.cancel.load(Ordering::Acquire), "{stale}");
        if reply.omitted == 0 {
            *latest = Some(Report { jdk, inputs, bytes });
        }
        Ok(reply)
    }
}

fn encode_sources(mut units: Vec<(File, String)>, files: &mut Vec<File>) -> Result<Vec<u8>> {
    // The selected file gets priority under the scan budget. Its position
    // in that scan must not change javac's IDs for inherited members.
    units.sort_unstable_by(|(left, _), (right, _)| left.path.cmp(&right.path));
    let mut request = u32::try_from(units.len())?.to_be_bytes().to_vec();
    for (file, content) in units {
        let filename = file
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .context("Invalid Java source name")?;
        request.extend_from_slice(&u32::try_from(files.len())?.to_be_bytes());
        for value in [filename, &content] {
            request.extend_from_slice(&u32::try_from(value.len())?.to_be_bytes());
            request.extend_from_slice(value.as_bytes());
        }
        files.push(file);
    }
    Ok(request)
}

struct Scope {
    tree: WorktreeId,
    server: LanguageServerId,
    generation: u64,
    model: Arc<JavaProjectSnapshot>,
    files: worktree::Snapshot,
    access: Access,
    filter: Option<InputFilter>,
    fs: Arc<dyn fs::Fs>,
    jdks: settings::JdkSettingsContent,
    roots: Vec<PathBuf>,
    dirty: BTreeSet<PathBuf>,
    cancel: Arc<AtomicBool>,
}

fn ensure_trusted(
    project: &Project,
    tree: WorktreeId,
    server: LanguageServerId,
    cx: &mut App,
) -> Result<()> {
    let message = i18n::t("Persistence requires a trusted, local, unshared Java project.");
    ensure!(
        project.is_local()
            && !project.is_shared()
            && TrustedWorktrees::try_get_global(cx).is_some(),
        "{message}"
    );
    project
        .lsp_store()
        .update(cx, |store, cx| store.trusted_jdt(server, tree, cx))
        .ok()
        .context(message)?;
    Ok(())
}

fn dirty(project: &Project, cx: &App) -> BTreeSet<PathBuf> {
    project
        .opened_buffers(cx)
        .iter()
        .filter_map(|b| {
            let b = b.read(cx);
            if !b.is_dirty() && !b.has_conflict() {
                return None;
            }
            let path = b.file()?.as_local()?.abs_path(cx);
            supported(&path).then_some(path)
        })
        .collect()
}

fn file_module<'a>(model: &'a JavaProjectSnapshot, path: &Path) -> Option<(&'a Path, bool)> {
    let [owner] = model.owners(path) else {
        return None;
    };
    let JavaPathKind::Root(kind) = owner.kind else {
        return None;
    };
    if path.extension().is_some_and(|e| e == "java") && kind != JavaRootKind::Source {
        return None;
    }
    let module = model.module(&owner.module)?;
    let root = module
        .roots
        .iter()
        .filter(|root| path.starts_with(&root.path))
        .max_by_key(|root| root.path.components().count())?;
    if root.generated.is_some() {
        return None;
    }
    Some((&owner.module, root.test))
}

impl Scope {
    fn new(
        project: &Project,
        path: &Path,
        filter: Option<InputFilter>,
        cx: &mut App,
    ) -> Result<Self> {
        let message = i18n::t("Open a Java or XML source in an imported Java module.");
        ensure!(supported(path), "{message}");
        let tree = project
            .find_project_path(path, cx)
            .context(message)?
            .worktree_id;
        let mut imports = project.java_projects_for_worktree(tree);
        let (server, state) = imports.next().context(message)?;
        ensure!(
            imports.next().is_none() && state.status() == &JavaImportStatus::Ready,
            "{}",
            i18n::t("Wait for the Java project import before inspecting mappings.")
        );
        let model = state.snapshot().context(message)?.clone();
        ensure_trusted(project, tree, server, cx)?;
        let handle = project.worktree_for_id(tree, cx).context(message)?;
        let worktree = handle.read(cx);
        ensure!(
            worktree.abs_path() == model.root && file_module(&model, path).is_some(),
            "{message}"
        );
        let scope = Self {
            tree,
            server,
            generation: state.generated_revision(),
            model,
            files: worktree.snapshot(),
            access: Access::new(project, tree, cx).context(message)?,
            filter,
            fs: project.fs().clone(),
            jdks: java_runtime::jdk_settings(cx),
            roots: java_runtime::local_roots(&project.worktree_store, cx),
            dirty: dirty(project, cx),
            cancel: Arc::default(),
        };
        ensure!(scope.allowed(path), "{message}");
        ensure!(
            !scope.dirty.contains(path),
            "{}",
            i18n::t("Save this file before inspecting persistence mappings.")
        );
        Ok(scope)
    }

    fn allowed(&self, path: &Path) -> bool {
        self.filter.as_ref().is_none_or(|filter| filter(path)) && self.access.allows(path)
    }

    fn related_modules(&self, selected: &Path) -> BTreeSet<PathBuf> {
        let mut modules = super::resolver::related_modules(&self.model, selected);
        if let Some(filter) = &self.filter {
            // Even an external dependency must not be selected solely from
            // the classpath of a module withheld from the context request.
            modules.retain(|path| filter(path));
        }
        modules
    }

    fn deferred(&self, path: &Path) -> Result<Vec<Arc<RelPath>>> {
        if self.files.deferred_scan_dir_count() == 0 {
            return Ok(Vec::new());
        }
        let (selected, test) =
            file_module(&self.model, path).context("Missing Java source root")?;
        let modules = self.related_modules(selected);
        let roots = modules
            .iter()
            .filter_map(|module| self.model.module(module))
            .flat_map(|module| &module.roots)
            .filter(|root| {
                root.generated.is_none()
                    && (test || !root.test)
                    && root.path.starts_with(&self.model.root)
                    && self.allowed(&root.path)
            })
            .map(|root| &root.path)
            .collect::<BTreeSet<_>>();
        Ok(self
            .files
            .entries(false, 0)
            .filter(|entry| {
                entry.kind.is_unloaded()
                    && !entry.is_private
                    && !entry.is_hidden
                    && !entry.is_external
                    && !entry.is_ignored
                    && entry.canonical_path.is_none()
            })
            .filter_map(|entry| {
                let dir = self.model.root.join(entry.path.as_std_path());
                (self.allowed(&dir)
                    && roots
                        .iter()
                        .any(|root| root.starts_with(&dir) || dir.starts_with(root)))
                .then(|| entry.path.clone())
            })
            .take(2049)
            .collect())
    }

    fn visible(&self, path: &Path) -> bool {
        if !self.allowed(path) {
            return false;
        }
        let Ok(relative) = path.strip_prefix(&self.model.root) else {
            return false;
        };
        let Ok(rel) = RelPath::new(relative, self.files.path_style()) else {
            return false;
        };
        !self.files.is_path_ignored(&rel)
            && self.files.entry_for_path(&rel).is_some_and(|e| {
                e.is_file()
                    && !e.is_hidden
                    && !e.is_private
                    && !e.is_external
                    && e.canonical_path.is_none()
            })
    }

    fn open(&self, path: &Path, limit: usize) -> Result<std::fs::File> {
        let unavailable = i18n::t("The mapping file is unavailable or has changed.");
        ensure!(
            path.is_absolute()
                && path.symlink_metadata().is_ok_and(|m| m.is_file())
                && path
                    .canonicalize()
                    .is_ok_and(|real| SanitizedPath::new(&real).as_path() == path),
            "{unavailable}"
        );
        let file = std::fs::File::open(path).ok().context(unavailable)?;
        let actual = fs::FileHandle::current_path(&file, &self.fs)
            .ok()
            .context(unavailable)?;
        let metadata = file.metadata()?;
        ensure!(
            SanitizedPath::new(&actual).as_path() == path
                && metadata.is_file()
                && metadata.len() <= limit as u64,
            "{unavailable}"
        );
        Ok(file)
    }

    fn source(&self, path: &Path) -> Result<(String, [u8; 32])> {
        let unavailable = i18n::t("The mapping file is unavailable or has changed.");
        ensure!(
            self.visible(path)
                && file_module(&self.model, path).is_some()
                && !self.dirty.contains(path),
            "{unavailable}"
        );
        let mut file = self.open(path, MAX_FILE)?;
        let info = file.metadata()?;
        let mut data = Vec::new();
        (&mut file)
            .take(MAX_FILE as u64 + 1)
            .read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 == info.len() && file.metadata()?.modified()? == info.modified()?,
            "{unavailable}"
        );
        let hash = Sha256::digest(&data).into();
        let text = String::from_utf8(data).ok().context(unavailable)?;
        let text = text
            .strip_prefix('\u{feff}')
            .unwrap_or(&text)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        Ok((text, hash))
    }

    async fn libraries(&self, modules: &BTreeSet<PathBuf>, test: bool) -> (Vec<Vec<u8>>, bool) {
        let maven = std::env::var_os("MAVEN_REPO_LOCAL")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".m2/repository"));
        let gradle = std::env::var_os("GRADLE_USER_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| paths::home_dir().join(".gradle"))
            .join("caches/modules-2/files-2.1");
        let mut jars = BTreeMap::<&str, BTreeSet<&Path>>::new();
        let mut incomplete = false;
        for module in modules.iter().filter_map(|path| self.model.module(path)) {
            for library in &module.libraries {
                if library.test && !test {
                    continue;
                }
                let path = library.binary.as_path();
                if let Some(artifact) = api_jar(path) {
                    jars.entry(artifact).or_default().insert(path);
                }
            }
        }
        let mut bytes = Vec::new();
        let mut remaining = 64 * 1024 * 1024usize;
        for group in jars.values() {
            // Different versions must never be selected by filesystem order.
            let Some(path) = group.first().copied().filter(|_| group.len() == 1) else {
                incomplete = true;
                continue;
            };
            if !library_allowed(path, &self.roots, &maven, &gradle, |file| {
                self.visible(file)
            }) {
                incomplete = true;
                continue;
            }
            let read = async {
                let mut file = self.open(path, remaining.min(32 * 1024 * 1024))?;
                crate::maven::archive::validate_binary_jar(&mut file).await?;
                file.rewind()?;
                let mut data = Vec::new();
                file.take(remaining as u64 + 1).read_to_end(&mut data)?;
                ensure!(
                    data.len() <= remaining && data.starts_with(b"PK\x03\x04"),
                    "Invalid class path archive"
                );
                anyhow::Ok(data)
            }
            .await;
            match read {
                Ok(data) => {
                    remaining -= data.len();
                    bytes.push(data);
                }
                Err(_) => incomplete = true,
            }
        }
        (bytes, incomplete)
    }

    async fn scan(
        self,
        path: PathBuf,
        reader: Arc<Reader>,
        executor: gpui::BackgroundExecutor,
    ) -> Result<Arc<OrmIndex>> {
        let (selected, test) =
            file_module(&self.model, &path).context("Missing Java source root")?;
        let module = self.model.module(selected).context("Missing Java module")?;
        let name = module.name.clone().unwrap_or_else(|| {
            module
                .directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let modules = self.related_modules(selected);
        let mut incomplete = modules
            .iter()
            .any(|p| !self.model.unresolved_dependencies(p).is_empty());
        let mut units = Vec::new();
        let mut digests = BTreeMap::new();
        let mut mappings = Vec::new();
        let mut xml_remaining = 64 * 1024 * 1024usize;
        let mut remaining = MAX_BYTES;
        let mut issues = Vec::new();
        let others = self.files.files(false, 0).filter_map(|entry| {
            if !matches!(entry.path.extension(), Some("java" | "xml")) {
                return None;
            }
            let file = self.model.root.join(entry.path.as_std_path());
            (file != path).then_some(file)
        });
        for candidate in std::iter::once(path.clone()).chain(others) {
            ensure!(
                !self.cancel.load(Ordering::Acquire),
                "{}",
                i18n::t("The persistence model changed. Refresh to continue.")
            );
            let Some((owner, is_test)) = file_module(&self.model, &candidate) else {
                continue;
            };
            if !modules.contains(owner) || is_test && !test || !self.visible(&candidate) {
                continue;
            }
            let Some(filename) = candidate.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let java = filename.ends_with(".java");
            if java && !java_name(filename) {
                continue;
            }
            if digests.len() >= MAX_FILES || remaining == 0 {
                incomplete = true;
                break;
            }
            let (content, digest) = match self.source(&candidate) {
                Ok(input) => input,
                Err(error) if candidate == path => return Err(error),
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            };
            if content.len() > remaining {
                incomplete = true;
                break;
            }
            remaining -= content.len();
            let file = File {
                path: candidate.clone(),
                module: owner.to_owned(),
                name: self
                    .model
                    .module(owner)
                    .and_then(|module| module.name.clone())
                    .unwrap_or_else(|| {
                        owner
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    }),
                test: is_test,
                lines: content
                    .split('\n')
                    .map(|s| s.encode_utf16().count() as u32)
                    .collect(),
            };
            if java {
                units.push((file, content));
            } else {
                match xml::parse(&content) {
                    Ok(Some(doc)) => {
                        let Some(remaining) = xml_remaining.checked_sub(doc.estimated_bytes())
                        else {
                            incomplete = true;
                            break;
                        };
                        xml_remaining = remaining;
                        mappings.push((file, doc));
                    }
                    Ok(None) => continue,
                    Err(_) => {
                        incomplete = true;
                        if let Some(site) = file.site(Range::default()) {
                            issues.push(Row::issue(
                                site,
                                i18n::t("Invalid or unsupported mapping XML"),
                            ));
                        }
                    }
                }
            }
            digests.insert(candidate, digest);
        }
        let mut files = Vec::with_capacity(digests.len());
        let mut types = Vec::new();
        if !units.is_empty() {
            let request = encode_sources(units, &mut files)?;
            let (libraries, partial) = self.libraries(&modules, test).await;
            incomplete |= partial;
            let reply = reader.analyze(&self, request, libraries, &executor).await?;
            incomplete |= reply.omitted > 0;
            types = reply.types;
        }
        let mut documents = Vec::with_capacity(mappings.len());
        for (file, document) in mappings {
            documents.push((files.len(), document));
            files.push(file);
        }
        let mut rows =
            super::resolver::resolve(&self.model, &files, &mut types, &documents, &mut incomplete);
        rows.extend(issues);
        let origin = Origin {
            model: Arc::downgrade(&self.model),
            tree: self.tree,
            server: self.server,
            files: digests,
            generation: self.generation,
            cancel: self.cancel,
        };
        let mut index = OrmIndex::new(name, rows, incomplete, Some(origin));
        for (id, doc) in &documents {
            let Some(file) = files.get(*id) else { continue };
            let starts = doc
                .statements
                .iter()
                .map(|s| (s.id.range.start, s.range))
                .collect::<BTreeMap<_, _>>();
            for &item in index.paths.get(&file.path).into_iter().flatten() {
                if let Some(row) = index.rows.get(item)
                    && row.primary.path == file.path
                    && matches!(row.kind, Kind::Statement | Kind::Jpql | Kind::Native)
                    && let Some(range) = starts.get(&row.primary.range.start)
                {
                    index
                        .statements
                        .entry(file.path.clone())
                        .or_default()
                        .push((*range, item));
                }
            }
        }
        for statements in index.statements.values_mut() {
            statements.sort_unstable_by_key(|(range, _)| range.start);
        }
        Ok(Arc::new(index))
    }
}

fn library_allowed(
    path: &Path,
    roots: &[PathBuf],
    maven: &Path,
    gradle: &Path,
    visible: impl FnOnce(&Path) -> bool,
) -> bool {
    if roots.iter().any(|root| path.starts_with(root)) {
        visible(path)
    } else {
        path.starts_with(maven) || path.starts_with(gradle)
    }
}

fn java_name(name: &str) -> bool {
    name.strip_suffix(".java").is_some_and(|stem| {
        stem.len() <= 512
            && !stem.is_empty()
            && stem
                .chars()
                .enumerate()
                .all(|(n, c)| c == '_' || c == '$' || c.is_alphabetic() || n > 0 && c.is_numeric())
    })
}

pub(crate) fn supports_mapping(model: &JavaProjectSnapshot, path: &Path) -> bool {
    let Some((module, test)) = file_module(model, path) else {
        return false;
    };
    if path.extension().is_some_and(|extension| extension == "xml") {
        return true;
    }
    if !path
        .extension()
        .is_some_and(|extension| extension == "java")
    {
        return false;
    }
    super::resolver::related_modules(model, module)
        .iter()
        .filter_map(|directory| model.module(directory))
        .flat_map(|module| &module.libraries)
        .any(|library| {
            (test || !library.test)
                && matches!(
                    api_jar(&library.binary),
                    Some(
                        "jakarta.persistence-api"
                            | "javax.persistence-api"
                            | "hibernate-jpa-2.1-api"
                            | "spring-data-jpa"
                            | "spring-data-commons"
                            | "mybatis"
                    )
                )
        })
}

fn api_jar(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?.strip_suffix(".jar")?;
    [
        "jakarta.persistence-api",
        "javax.persistence-api",
        "hibernate-jpa-2.1-api",
        "spring-data-jpa",
        "spring-data-commons",
        "mybatis",
        "spring-core",
        "spring-beans",
        "spring-context",
    ]
    .into_iter()
    .find(|id| {
        name.strip_prefix(id)
            .and_then(|s| s.strip_prefix('-'))
            .is_some_and(|version| {
                version.starts_with(|c: char| c.is_ascii_digit())
                    && !version.ends_with("-sources")
                    && !version.ends_with("-javadoc")
                    && !version.ends_with("-tests")
            })
    })
}

impl Project {
    pub fn java_orm(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<OrmIndex>>> {
        self.load_orm(path, Consumer::Explorer, None, cx)
    }

    pub(crate) fn related_orm(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<OrmIndex>>> {
        self.load_orm(path, Consumer::Related, None, cx)
    }

    pub(crate) fn java_context_orm(
        &mut self,
        path: PathBuf,
        filter: InputFilter,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<OrmIndex>>> {
        self.load_orm(path, Consumer::JavaContext, Some(filter), cx)
    }

    fn load_orm(
        &mut self,
        path: PathBuf,
        consumer: Consumer,
        filter: Option<InputFilter>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<OrmIndex>>> {
        let scope = match Scope::new(self, &path, filter.clone(), cx) {
            Ok(s) => s,
            Err(error) => return Task::ready(Err(error)),
        };
        let cancel = scope.cancel.clone();
        self.orm.requests.insert(
            (scope.tree, consumer),
            Request {
                server: scope.server,
                cancel: cancel.clone(),
                loading_directories: true,
            },
        );
        let executor = cx.background_executor().clone();
        cx.spawn(async move |project, cx| {
            let stale = i18n::t("The persistence model changed. Refresh to continue.");
            let scan = project
                .read_with(cx, |p, cx| {
                    let handle = p.worktree_for_id(scope.tree, cx)?;
                    Some(handle.read(cx).as_local()?.scan_complete())
                })?
                .context(stale)?;
            scan.await;
            ensure!(!cancel.load(Ordering::Acquire), "{stale}");
            let mut scope =
                project.update(cx, |p, cx| Scope::new(p, &path, filter.clone(), cx))??;
            // Opening a single Java file may have loaded only its own package.
            // Request the deferred source and resource subdirectories in batches
            // without changing the user's project tree expansion or scan depth.
            let mut visited = BTreeSet::new();
            let mut truncated = false;
            while scope.files.deferred_scan_dir_count() > 0 {
                ensure!(!cancel.load(Ordering::Acquire), "{stale}");
                let selected = path.clone();
                let (previous, dirs) = cx
                    .background_spawn(async move {
                        let dirs = scope.deferred(&selected)?;
                        anyhow::Ok((scope, dirs))
                    })
                    .await?;
                scope = previous;
                if dirs.is_empty() {
                    break;
                }
                if dirs.len() + visited.len() > 2048
                    || dirs.iter().any(|p| !visited.insert(p.clone()))
                {
                    truncated = true;
                    break;
                }
                let mut refresh = project.update(cx, |p, cx| {
                    ensure!(!cancel.load(Ordering::Acquire), "{stale}");
                    ensure_trusted(p, scope.tree, scope.server, cx)?;
                    let handle = p
                        .worktree_for_id(scope.tree, cx)
                        .context("Missing Java worktree")?;
                    let local = handle
                        .read(cx)
                        .as_local()
                        .context("Missing local worktree")?;
                    anyhow::Ok(local.refresh_entries_for_paths(dirs))
                })??;
                refresh.next().await;
                scope = project.update(cx, |p, cx| Scope::new(p, &path, filter.clone(), cx))??;
            }
            let reader = project.update(cx, |p, cx| {
                ensure_trusted(p, scope.tree, scope.server, cx)?;
                let request = p.orm.requests.get(&(scope.tree, consumer)).context(stale)?;
                ensure!(
                    !cancel.load(Ordering::Acquire)
                        && request.server == scope.server
                        && Arc::ptr_eq(&request.cancel, &cancel),
                    "{stale}"
                );
                // Directory discovery yields to the UI. Re-read permissions and unsaved state
                // before using any file, and never let a late scan replace a newer request.
                scope = Scope::new(p, &path, filter, cx)?;
                ensure!(
                    scope.visible(&path),
                    "{}",
                    i18n::t("The mapping file is unavailable or has changed.")
                );
                scope.cancel = cancel;
                p.orm
                    .requests
                    .get_mut(&(scope.tree, consumer))
                    .context(stale)?
                    .loading_directories = false;
                anyhow::Ok(p.orm.reader(&scope))
            })??;
            let mut index = cx
                .background_spawn(scope.scan(path, reader, executor))
                .await?;
            if truncated && let Some(index) = Arc::get_mut(&mut index) {
                index.incomplete = true;
            }
            project.update(cx, |project, cx| {
                project.check_orm(&index, cx)?;
                Ok(index)
            })?
        })
    }

    pub fn orm_current(&self, index: &OrmIndex, _cx: &App) -> bool {
        let Some(origin) = &index.origin else {
            return cfg!(any(test, feature = "test-support"));
        };
        !origin.cancel.load(Ordering::Acquire)
            && self.is_local()
            && !self.is_shared()
            && self.java_project(origin.tree).is_some_and(|state| {
                state.status() == &JavaImportStatus::Ready
                    && state.generated_revision() == origin.generation
                    && state
                        .snapshot()
                        .is_some_and(|s| origin.model.ptr_eq(&Arc::downgrade(s)))
            })
    }

    fn check_orm(&self, index: &OrmIndex, cx: &mut App) -> Result<()> {
        ensure!(
            self.orm_current(index, cx),
            "{}",
            i18n::t("The persistence model changed. Refresh to continue.")
        );
        let origin = index
            .origin
            .as_ref()
            .context("Missing persistence origin")?;
        ensure_trusted(self, origin.tree, origin.server, cx)
    }

    pub fn open_orm_location(
        &mut self,
        index: &Arc<OrmIndex>,
        site: &Site,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        let index = index.clone();
        let site = site.clone();
        cx.spawn(async move |project, cx| {
            let message = i18n::t("The mapping file is unavailable or has changed.");
            let origin = index.origin.as_ref().context(message)?;
            let hash = *origin.files.get(&site.path).context(message)?;
            ensure!(
                index
                    .paths
                    .get(&site.path)
                    .is_some_and(|hits| hits.iter().any(|id| index
                        .rows
                        .get(*id)
                        .is_some_and(|row| row.primary == site || row.targets.contains(&site)))),
                "{message}"
            );
            let validate = |project: &Project, cx: &mut App| -> Result<Scope> {
                project.check_orm(&index, cx)?;
                let scope = Scope::new(project, &site.path, None, cx)?;
                ensure!(
                    scope.tree == origin.tree && scope.server == origin.server,
                    "{message}"
                );
                Ok(scope)
            };
            let scope = project.update(cx, |project, cx| validate(project, cx))??;
            let path = site.path.clone();
            cx.background_spawn(async move {
                ensure!(scope.source(&path)?.1 == hash, "{message}");
                anyhow::Ok(())
            })
            .await?;
            let buffer = project
                .update(cx, |p, cx| {
                    validate(p, cx)?;
                    anyhow::Ok(p.open_local_buffer(&site.path, cx))
                })??
                .await?;
            let (scope, snapshot, version) = project.update(cx, |p, cx| {
                let scope = validate(p, cx)?;
                let b = buffer.read(cx);
                anyhow::Ok((scope, b.snapshot(), b.version()))
            })??;
            let path = site.path.clone();
            cx.background_spawn(async move {
                let (text, actual) = scope.source(&path)?;
                ensure!(actual == hash && snapshot.text() == text, "{message}");
                anyhow::Ok(())
            })
            .await?;
            project.update(cx, |p, cx| {
                validate(p, cx)?;
                let b = buffer.read(cx);
                ensure!(
                    !b.is_dirty()
                        && !b.has_conflict()
                        && b.version() == version
                        && b.file().is_some_and(|file| !file.is_private()
                            && file.as_local().is_some_and(|f| f.abs_path(cx) == site.path)),
                    "{message}"
                );
                let point =
                    |position: Position| text::PointUtf16::new(position.line, position.character);
                let start = point(site.range.start);
                let end = point(site.range.end);
                ensure!(
                    start <= end
                        && b.clip_point_utf16(text::Unclipped(start), text::Bias::Left) == start
                        && b.clip_point_utf16(text::Unclipped(end), text::Bias::Left) == end,
                    "{message}"
                );
                Ok(crate::Location {
                    buffer: buffer.clone(),
                    range: b.anchor_after(start)..b.anchor_before(end),
                })
            })?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_input_order_is_stable_across_entry_points_and_preserves_file_ids() -> Result<()> {
        let unit = |path: &str, source: &str| {
            (
                File {
                    path: PathBuf::from(path),
                    module: PathBuf::from("domain"),
                    name: "domain".into(),
                    test: false,
                    lines: vec![source.len() as u32],
                },
                source.to_owned(),
            )
        };
        let base = || unit("a/Owner.java", "parent");
        let child = || unit("b/Owner.java", "child");
        let mut forward = Vec::new();
        let mut reverse = Vec::new();
        let request = encode_sources(vec![base(), child()], &mut forward)?;
        let other = encode_sources(vec![child(), base()], &mut reverse)?;
        assert_eq!(request, other);
        for files in [forward, reverse] {
            assert_eq!(files.len(), 2);
            assert_eq!(
                files.first().context("owner")?.path,
                Path::new("a/Owner.java")
            );
            assert_eq!(
                files.last().context("child")?.path,
                Path::new("b/Owner.java")
            );
        }
        let changed = encode_sources(vec![base(), unit("b/Owner.java", "other")], &mut Vec::new())?;
        let inputs = compiler_inputs(&request, &[vec![1], vec![2, 3]]);
        assert_ne!(inputs, compiler_inputs(&changed, &[vec![1], vec![2, 3]]));
        assert_ne!(inputs, compiler_inputs(&other, &[vec![1, 2], vec![3]]));
        assert_ne!(inputs, compiler_inputs(&other, &[vec![2, 3], vec![1]]));
        Ok(())
    }

    #[test]
    fn navigation_invalidation_and_closing_the_compiler_owner_are_distinct() {
        let tree = WorktreeId::from_usize(1);
        let other = WorktreeId::from_usize(2);
        let server = LanguageServerId(8);
        for close in 0..3 {
            let mut state = State::default();
            let reader = Arc::<Reader>::default();
            let retained = Arc::downgrade(&reader);
            state.compilation = Some(Compilation {
                tree,
                server,
                model: Weak::new(),
                reader,
            });
            state.remove(other);
            state.remove_server(LanguageServerId(7));
            state.invalidate(tree);
            assert!(retained.upgrade().is_some());
            match close {
                0 => state.remove(tree),
                1 => state.remove_server(server),
                _ => state.clear(),
            }
            assert!(retained.upgrade().is_none());
        }
    }

    #[test]
    fn an_archive_inside_a_worktree_must_pass_its_scope_even_under_a_cache_path() {
        let root = PathBuf::from("maven/worktree");
        let maven = Path::new("maven");
        let gradle = Path::new("gradle");
        let roots = vec![root.clone()];
        let allowed = |path: &Path| !path.starts_with(root.join("disabled"));
        for path in ["maven/artifact.jar", "gradle/artifact.jar"] {
            assert!(library_allowed(
                Path::new(path),
                &roots,
                maven,
                gradle,
                |_| false
            ));
        }
        assert!(!library_allowed(
            Path::new("other/artifact.jar"),
            &roots,
            maven,
            gradle,
            |_| true
        ));
        assert!(!library_allowed(
            &root.join("disabled/artifact.jar"),
            &roots,
            maven,
            gradle,
            allowed
        ));
        assert!(library_allowed(
            &root.join("public/artifact.jar"),
            &roots,
            maven,
            gradle,
            allowed
        ));
        assert!(library_allowed(
            &root.join("disabled/artifact.jar"),
            &roots,
            maven,
            gradle,
            |_| true
        ));
    }
}
