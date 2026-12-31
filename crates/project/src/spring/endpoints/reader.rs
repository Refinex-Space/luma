use super::*;
use crate::spring::{Scan, verified_handle};
use crate::{
    java_project::{JavaProjectSnapshot, JavaRootKind},
    spring::{graph, service::Launch},
};
use futures::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use serde::Serialize;
use std::{sync::Weak, time::Duration};

use worktree::{Snapshot, WorktreeSettings};

const MAX_FILES: usize = 2048;
const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_REPLY: usize = 12 * 1024 * 1024;

pub(super) struct Input {
    pub scan: async_channel::Sender<Scan>,
    pub executor: gpui::BackgroundExecutor,
    pub index: Arc<BeanIndex>,
    pub project: Arc<JavaProjectSnapshot>,
    pub modules: Arc<crate::spring::Modules>,
    pub fs: Arc<dyn fs::Fs>,
    pub files: Snapshot,
    pub settings: WorktreeSettings,
    pub launch: Launch,
    pub others: Vec<PathBuf>,
    pub lifetime: Weak<()>,
}

#[derive(Serialize)]
struct Source {
    id: usize,
    name: String,
    content: String,
    controllers: Vec<String>,
}

#[derive(Serialize)]
struct Sources {
    sources: Vec<Source>,
}

#[derive(Deserialize)]
struct Span {
    id: usize,
    range: lsp::Range,
}

#[derive(Deserialize)]
struct Binding {
    kind: String,
    name: String,
    ty: Option<String>,
    required: bool,
    location: Option<Span>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Handler {
    controller_id: usize,
    controller: String,
    method: String,
    paths: Vec<String>,
    methods: Vec<String>,
    params: Vec<String>,
    headers: Vec<String>,
    consumes: Vec<String>,
    produces: Vec<String>,
    version: Option<String>,
    parameters: Vec<Binding>,
    response_body: bool,
    response_type: Option<String>,
    origin: Origin,
    uncertain: bool,
    location: Span,
    declaration: Span,
    contract: Option<Span>,
    contract_declaration: Option<Span>,
    type_mapping: Option<Span>,
    mapping: Span,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply {
    Need {
        group: usize,
        need: Vec<String>,
    },
    Complete {
        endpoints: Vec<Handler>,
        omitted: usize,
    },
}

struct Group {
    roots: BTreeSet<PathBuf>,
    sent: BTreeSet<PathBuf>,
    turns: usize,
}

struct Document {
    path: PathBuf,
    group: usize,
    lines: Vec<u32>,
    controllers: BTreeMap<String, usize>,
}

struct Session<'a> {
    input: &'a Input,
    snapshot: Snapshot,
    groups: Vec<Group>,
    files: Vec<Document>,
    bytes: usize,
    lookups: usize,
    omitted: usize,
}

fn java_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        })
}

// A visible production root can contain a second module or a test source
// root. Only the nearest real owner's exact root grants access.
fn allowed_root(
    path: &Path,
    sources: &[crate::java_project::JavaSourceRoot],
    roots: &BTreeSet<PathBuf>,
) -> bool {
    sources
        .iter()
        .filter(|source| path.starts_with(&source.path))
        .max_by_key(|source| source.path.components().count())
        .is_some_and(|source| source.kind == JavaRootKind::Source && roots.contains(&source.path))
}

impl Input {
    fn check(&self) -> Result<()> {
        ensure!(self.lifetime.strong_count() != 0, "Spring index changed");
        Ok(())
    }

    fn visible(&self, path: &Path, roots: &BTreeSet<PathBuf>) -> bool {
        let root = &self.project.root;
        path.extension().is_some_and(|s| s == "java")
            && crate::spring::owned_path(root, &self.others, path)
            && graph::visible_source(&self.files, &self.settings, root, path)
            && match self.project.owners(path) {
                [owner]
                    if owner.kind
                        == crate::java_project::JavaPathKind::Root(JavaRootKind::Source) =>
                {
                    self.project
                        .module(&owner.module)
                        .is_some_and(|module| allowed_root(path, &module.roots, roots))
                }
                _ => false,
            }
    }
}

impl Session<'_> {
    // A deferred directory has no entry for the file yet. Ask the worktree to
    // apply its own ignore rules before any of that file's bytes cross the pipe.
    async fn confirm<'a>(
        &mut self,
        group: usize,
        paths: impl Iterator<Item = &'a PathBuf>,
    ) -> Result<()> {
        let roots = &self
            .groups
            .get(group)
            .context("Missing source group")?
            .roots;
        let mut pending = Vec::new();
        for path in paths {
            if !self.input.visible(path, roots) {
                continue;
            }
            let relative = util::rel_path::RelPath::new(
                path.strip_prefix(&self.input.project.root)?,
                self.snapshot.path_style(),
            )?;
            if self.snapshot.entry_for_path(&relative).is_none() {
                pending.push(Arc::from(relative));
            }
        }
        if !pending.is_empty() {
            self.input.check()?;
            let (done, receive) = futures::channel::oneshot::channel();
            self.input
                .scan
                .send(Scan {
                    paths: pending,
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!("Spring project closed"))?;
            self.snapshot = receive.await?;
            self.input.check()?;
        }
        Ok(())
    }

    fn read(
        &mut self,
        group: usize,
        path: PathBuf,
        controllers: BTreeMap<String, usize>,
    ) -> Result<Option<Source>> {
        self.input.check()?;
        self.lookups += 1;
        ensure!(
            self.lookups <= 32000 && self.files.len() < MAX_FILES,
            "Spring source limit reached"
        );
        let context = self
            .groups
            .get_mut(group)
            .context("Invalid Spring source group")?;
        if context.sent.contains(&path) || !self.input.visible(&path, &context.roots) {
            return Ok(None);
        }
        let root = &self.input.project.root;
        let relative =
            util::rel_path::RelPath::new(path.strip_prefix(root)?, self.snapshot.path_style())?;
        if !self
            .snapshot
            .entry_for_path(&relative)
            .is_some_and(|entry| entry.is_file() && !entry.is_ignored)
            || !graph::visible_source(&self.snapshot, &self.input.settings, root, &path)
        {
            return Ok(None);
        }
        let Ok(meta) = path.symlink_metadata() else {
            return Ok(None);
        };
        if !meta.is_file()
            || meta.len() > 2 * 1024 * 1024
            || !path
                .canonicalize()
                .is_ok_and(|actual| util::paths::SanitizedPath::new(&actual).as_path() == path)
        {
            self.omitted += 1;
            return Ok(None);
        }
        self.input.check()?;
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            return Ok(None);
        };
        let mut content = String::new();
        let file = std::fs::File::open(&path)?;
        ensure!(
            verified_handle(&file, &path, &self.input.fs)?,
            "Spring source moved"
        );
        self.input.check()?;
        let mut bounded = std::io::Read::take(file, 2 * 1024 * 1024 + 1);
        if std::io::Read::read_to_string(&mut bounded, &mut content).is_err()
            || content.len() > 2 * 1024 * 1024
        {
            self.omitted += 1;
            return Ok(None);
        }
        self.bytes += content.len();
        ensure!(self.bytes <= MAX_BYTES, "Spring source budget exceeded");
        self.input.check()?;
        let id = self.files.len();
        let lines = content
            .split('\n')
            .map(|line| line.trim_end_matches('\r').encode_utf16().count() as u32)
            .collect();
        context.sent.insert(path.clone());
        let source = Source {
            id,
            name,
            content,
            controllers: controllers.keys().cloned().collect(),
        };
        self.files.push(Document {
            group,
            path,
            lines,
            controllers,
        });
        Ok(Some(source))
    }

    async fn start(&mut self) -> Result<Vec<Sources>> {
        let mut modules = BTreeMap::new();
        for (id, bean) in self
            .input
            .index
            .beans
            .iter()
            .enumerate()
            .filter(|(_, b)| is_controller(b))
        {
            modules
                .entry((bean.module.clone(), bean.test))
                .or_insert_with(BTreeMap::new)
                .entry(bean.location.path.clone())
                .or_insert_with(BTreeMap::new)
                .insert(bean.ty.clone(), id);
        }
        ensure!(modules.len() <= 128, "Too many controller modules");
        let mut groups = Vec::new();
        for ((name, test), seeds) in modules {
            let mut roots = BTreeSet::new();
            for module in self.input.project.modules() {
                let Some(target) = module.name.as_deref() else {
                    continue;
                };
                for root in &module.roots {
                    if root.kind == JavaRootKind::Source
                        && self.input.index.visible(&name, test, target, root.test)
                        && self.input.modules.values().any(|entry| {
                            entry.directory == module.directory
                                && entry.owns_source_root(&root.path)
                        })
                        && crate::spring::owned_path(
                            &self.input.project.root,
                            &self.input.others,
                            &root.path,
                        )
                    {
                        roots.insert(root.path.clone());
                    }
                }
            }
            let group = self.groups.len();
            self.groups.push(Group {
                roots,
                sent: BTreeSet::new(),
                turns: 0,
            });
            let mut sources = Vec::new();
            self.confirm(group, seeds.keys()).await?;
            for (path, controllers) in seeds {
                if let Some(source) = self.read(group, path, controllers)? {
                    sources.push(source);
                } else {
                    self.omitted += 1;
                }
            }
            groups.push(Sources { sources });
        }
        Ok(groups)
    }

    async fn dependencies(&mut self, group: usize, names: Vec<String>) -> Result<Sources> {
        let context = self
            .groups
            .get_mut(group)
            .context("Invalid Spring module")?;
        context.turns += 1;
        ensure!(
            context.turns <= 6 && names.len() <= 1024,
            "Spring source query limit reached"
        );
        let roots = context.roots.clone();
        let mut paths = BTreeSet::new();
        for name in names {
            if !java_name(&name)
                || name.starts_with("java.")
                || name.starts_with("org.springframework.")
            {
                continue;
            }
            let mut relative = name.split('.').collect::<PathBuf>();
            relative.set_extension("java");
            let mut candidates = Vec::new();
            for root in &roots {
                self.lookups += 1;
                ensure!(self.lookups <= 32000, "Spring source query limit reached");
                let candidate = root.join(&relative);
                if self.input.visible(&candidate, &roots) && candidate.is_file() {
                    candidates.push(candidate);
                }
            }
            if candidates.len() > 1 {
                self.omitted += 1;
                continue;
            }
            if let Some(path) = candidates.pop() {
                paths.insert(path);
            }
        }
        self.confirm(group, paths.iter()).await?;
        let mut sources = Vec::new();
        for path in paths {
            if let Some(source) = self.read(group, path, BTreeMap::new())? {
                sources.push(source);
            }
        }
        Ok(Sources { sources })
    }
}

impl Session<'_> {
    fn location(&self, span: Span, group: usize) -> Option<Location> {
        let file = self.files.get(span.id)?;
        let valid = |p: Position| {
            file.lines
                .get(p.line as usize)
                .is_some_and(|length| p.character <= *length)
        };
        (file.group == group
            && span.range.start < span.range.end
            && valid(span.range.start)
            && valid(span.range.end))
        .then(|| Location {
            path: file.path.clone(),
            range: span.range,
        })
    }

    fn translate(&self, h: Handler) -> Option<Endpoint> {
        let document = self.files.get(h.controller_id)?;
        let controller = self
            .input
            .index
            .beans
            .get(*document.controllers.get(&h.controller)?)?;
        let group = document.group;
        let location = self.location(h.location, group)?;
        let declaration = self.location(h.declaration, group)?;
        let mapping = self.location(h.mapping, group)?;
        let (contract, contract_declaration) = match (h.contract, h.contract_declaration) {
            (None, None) => (None, None),
            (Some(name), Some(declaration)) => {
                let name = self.location(name, group)?;
                let declaration = self.location(declaration, group)?;
                if name.path != declaration.path
                    || name.range.start < declaration.range.start
                    || name.range.start >= name.range.end
                    || name.range.end > declaration.range.end
                {
                    return None;
                }
                (Some(name), Some(declaration))
            }
            _ => return None,
        };
        if location.path != declaration.path
            || location.range.start < declaration.range.start
            || location.range.end > declaration.range.end
            || !java_name(&h.method)
            || h.paths.is_empty()
            || h.paths.len() > 1024
            || h.parameters.len() > 255
            || !matches!(
                h.origin,
                Origin::Direct | Origin::Inherited | Origin::Composed
            )
        {
            return None;
        }
        let parameters = h
            .parameters
            .into_iter()
            .map(|binding| {
                if !matches!(
                    binding.kind.as_str(),
                    "PathVariable" | "RequestParam" | "RequestBody"
                ) {
                    return None;
                }
                let location = match binding.location {
                    Some(span) => Some(self.location(span, group)?),
                    None => None,
                };
                Some(Parameter {
                    kind: binding.kind,
                    name: binding.name,
                    ty: binding.ty,
                    required: binding.required,
                    location,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Endpoint {
            module: controller.module.clone(),
            test: controller.test,
            controller: h.controller,
            method: h.method,
            path: String::new(),
            paths: h.paths.into(),
            methods: h.methods,
            params: h.params,
            headers: h.headers,
            consumes: h.consumes,
            produces: h.produces,
            version: h.version,
            parameters,
            response_body: h.response_body,
            response_type: h.response_type,
            origin: h.origin,
            uncertain: h.uncertain || controller.conditional || !controller.profiles.is_empty(),
            conflicts: Vec::new(),
            location,
            declaration,
            contract,
            contract_declaration,
            type_mapping: h.type_mapping.and_then(|span| self.location(span, group)),
            mapping,
            controller_location: controller.location.clone(),
        })
    }

    async fn analyze(mut self) -> Result<(Vec<Endpoint>, usize)> {
        let groups = self.start().await?;
        if self.files.is_empty() {
            return Ok((Vec::new(), self.omitted));
        }
        let (mut child, _home) = self.input.launch.start_reader(
            &self.input.project.root,
            &self.input.others,
            "MappingReader.java",
            include_str!("MappingReader.java"),
            &self.input.lifetime,
        )?;
        let mut writer = child.stdin.take().context("Missing Spring input")?;
        let mut reader = BufReader::new(
            child
                .stdout
                .take()
                .context("Missing Spring output")?
                .take(MAX_REPLY as u64),
        );
        let mut message = serde_json::to_vec(&serde_json::json!({"groups":groups}))?;
        let mut line = String::new();
        loop {
            self.input.check()?;
            message.push(b'\n');
            for chunk in message.chunks(8192) {
                self.input.check()?;
                writer.write_all(chunk).await?;
            }
            writer.flush().await?;
            line.clear();
            reader.read_line(&mut line).await?;
            ensure!(line.ends_with('\n'), "Incomplete Spring compiler response");
            self.input.check()?;
            let reply: Reply = serde_json::from_str(&line)
                .map_err(|_| anyhow::anyhow!("Invalid Spring compiler response"))?;
            match reply {
                Reply::Need { group, need } => {
                    message = serde_json::to_vec(&self.dependencies(group, need).await?)?
                }
                Reply::Complete { endpoints, omitted } => {
                    drop(writer);
                    ensure!(
                        child.status().await?.success(),
                        "Spring compiler exited unexpectedly"
                    );
                    self.input.check()?;
                    let count = endpoints.len();
                    let values: Vec<_> = endpoints
                        .into_iter()
                        .filter_map(|handler| self.translate(handler))
                        .collect();
                    let missing = (count - values.len() + self.omitted).saturating_add(omitted);
                    return Ok((values, missing));
                }
            }
        }
    }
}

pub(super) async fn read(input: &Input) -> Result<(Vec<Endpoint>, usize)> {
    let session = Session {
        input,
        snapshot: input.files.clone(),
        groups: Vec::new(),
        files: Vec::new(),
        bytes: 0,
        lookups: 0,
        omitted: 0,
    };
    let watch = async {
        let start = std::time::Instant::now();
        loop {
            input.executor.timer(Duration::from_millis(100)).await;
            input.check()?;
            ensure!(
                start.elapsed() < Duration::from_secs(30),
                "Spring mapping query timed out"
            );
        }
    };
    smol::future::race(session.analyze(), watch).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_project::{JavaOrigin, JavaSourceRoot};

    #[test]
    fn nested_sources_do_not_inherit_the_outer_roots_visibility() {
        let root = PathBuf::from("module/src");
        let private = root.join("hidden/tests");
        let source = |path: PathBuf, test| JavaSourceRoot {
            path,
            kind: JavaRootKind::Source,
            kind_origin: JavaOrigin::Jdt,
            test,
            source_set: None,
            generated: None,
            output: None,
        };
        let roots = BTreeSet::from([root.clone()]);
        let normal = source(root.clone(), false);
        let nested = source(private.clone(), true);
        let sources = [normal, nested];
        assert!(allowed_root(&root.join("Public.java"), &sources, &roots));
        assert!(!allowed_root(&private.join("Test.java"), &sources, &roots));
        assert!(!allowed_root(
            &private.join("Other.java"),
            &sources[1..],
            &roots
        ));
        for name in [
            "..",
            "sample../Test",
            "x\\y",
            "x/y",
            "alpha:beta",
            "x.Test\n",
        ] {
            assert!(!java_name(name));
        }
    }

    #[gpui::test]
    fn recheck_the_opened_file_before_reading(cx: &mut gpui::TestAppContext) {
        check_handle(cx).expect("Compare the opened source with the requested path");
    }

    fn check_handle(cx: &mut gpui::TestAppContext) -> Result<()> {
        let fs: Arc<dyn fs::Fs> = fs::RealFs::new(None, cx.executor());
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?.join("Allowed.java");
        let file = std::fs::File::create(&path)?;
        assert!(verified_handle(
            &file,
            util::paths::SanitizedPath::new(&path).as_path(),
            &fs
        )?);
        assert!(!verified_handle(
            &file,
            &dir.path().join("Other.java"),
            &fs
        )?);
        Ok(())
    }
}
