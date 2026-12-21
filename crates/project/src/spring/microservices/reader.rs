use super::*;
use crate::{
    java_project::{JavaPathKind, JavaProjectSnapshot, JavaRootKind},
    spring::{self, Modules, Scan, beans::BeanIndex, graph, service::Launch},
};
use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};
use gpui::FutureExt as _;
use serde::{Deserialize, Serialize};
use std::{sync::Weak, time::Duration};
use util::{paths::SanitizedPath, rel_path::RelPath};
use worktree::{Snapshot, WorktreeSettings};

const MAX_FILES: usize = 4096;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPLY: u64 = 8 * 1024 * 1024;

pub(super) struct Input {
    pub beans: Arc<BeanIndex>,
    pub modules: Arc<Modules>,
    pub project: Arc<JavaProjectSnapshot>,
    pub settings: WorktreeSettings,
    pub snapshot: Snapshot,
    pub other_roots: Vec<PathBuf>,
    pub launch: Launch,
    pub lifetime: Weak<()>,
    pub fs: Arc<dyn fs::Fs>,
    pub scan: async_channel::Sender<Scan>,
    pub executor: gpui::BackgroundExecutor,
}

#[derive(Serialize)]
struct File {
    id: usize,
    name: String,
    content: String,
    #[serde(skip)]
    module: String,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    lines: Vec<u32>,
}

#[derive(Serialize)]
struct Group {
    own: Vec<usize>,
    visible: Vec<usize>,
}

#[derive(Serialize)]
struct Request {
    files: Vec<File>,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Site {
    id: usize,
    range: lsp::Range,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Declaration {
    kind: DeclarationKind,
    owner: String,
    method: Option<String>,
    service: Option<String>,
    context_id: Option<String>,
    fixed_url: bool,
    verb: Option<String>,
    path: Option<String>,
    site: Site,
    client: Option<Site>,
    mapping: Option<Site>,
    uncertain: bool,
}

#[derive(Deserialize)]
struct Reply {
    facts: Vec<Declaration>,
    omitted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(super) enum DeclarationKind {
    Client,
    Mapping,
    Call,
    LoadBalanced,
    RefreshScope,
    Discovery,
    EnableFeign,
}

pub(super) struct Fact {
    pub module: String,
    pub kind: DeclarationKind,
    pub owner: String,
    pub method: Option<String>,
    pub service: Option<String>,
    pub context_id: Option<String>,
    pub fixed_url: bool,
    pub verb: Option<String>,
    pub path: Option<String>,
    pub site: Location,
    pub client: Option<Link>,
    pub mapping: Option<Link>,
    pub uncertain: bool,
}

pub(super) struct Analysis {
    pub beans: Arc<BeanIndex>,
    pub facts: Vec<Fact>,
    pub limited: bool,
    pub omitted: usize,
}

fn service_expression(value: &str) -> bool {
    if let Some(expression) = value.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let (key, default) = expression
            .split_once(':')
            .map_or((expression, None), |(key, v)| (key, Some(v)));
        return service_name(key)
            && !crate::spring::configuration::sensitive(key)
            && default.is_none_or(service_name);
    }
    service_name(value)
}

fn public_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~/{}-".contains(&b))
        && path
            .split('/')
            .all(|part| safe_segment(part.trim_matches(['{', '}'])))
}

impl Request {
    fn site(&self, site: Site) -> Option<(&File, Location)> {
        let file = self.files.get(site.id)?;
        let valid = |point: lsp::Position| {
            file.lines
                .get(point.line as usize)
                .is_some_and(|n| *n >= point.character)
        };
        (valid(site.range.start) && valid(site.range.end) && site.range.start < site.range.end)
            .then(|| {
                (
                    file,
                    Location {
                        path: file.path.clone(),
                        range: site.range,
                    },
                )
            })
    }

    fn fact(&self, mut record: Declaration) -> Option<Fact> {
        let (file, site) = self.site(record.site)?;
        let link = |target: Site, title: &str| {
            let (file, location) = self.site(target)?;
            Some(Link {
                module: file.module.clone(),
                location,
                title: title.to_owned(),
            })
        };
        let client = match record.client {
            Some(value) => Some(link(value, "@FeignClient")?),
            None => None,
        };
        let mapping = match record.mapping {
            Some(value) => Some(link(value, record.verb.as_deref().unwrap_or("HTTP"))?),
            None => None,
        };
        if record
            .path
            .as_deref()
            .is_some_and(|path| !public_path(path))
        {
            record.path = None;
            record.uncertain = true;
        }
        if record
            .service
            .as_deref()
            .is_some_and(|service| !service_expression(service))
        {
            record.service = None;
            record.uncertain = true;
        }
        if record
            .context_id
            .as_deref()
            .is_some_and(|context| !service_expression(context))
        {
            // Keep the distinction between absent and explicitly unresolvable.
            record.context_id = Some(String::new());
            record.uncertain = true;
        }
        // An inherited mapping lives on the parent interface. Its client owns
        // the service configuration even if the interface comes from a library.
        let module = if record.kind == DeclarationKind::Mapping {
            client.as_ref()?.module.clone()
        } else {
            file.module.clone()
        };
        Some(Fact {
            module,
            kind: record.kind,
            owner: record.owner,
            method: record.method,
            service: record.service,
            context_id: record.context_id,
            fixed_url: record.fixed_url,
            verb: record.verb,
            path: record.path,
            site,
            client,
            mapping,
            uncertain: record.uncertain,
        })
    }
}

impl Input {
    fn check(&self) -> Result<()> {
        ensure!(self.lifetime.strong_count() != 0, "{}", stale());
        Ok(())
    }

    fn visible(&self, path: &Path) -> bool {
        spring::owned_path(&self.project.root, &self.other_roots, path)
            && graph::visible_source(&self.snapshot, &self.settings, &self.project.root, path)
    }

    fn candidates(&self) -> Result<(BTreeMap<PathBuf, String>, usize)> {
        let mut paths = BTreeMap::new();
        let mut omitted = 0;
        let mut budget = 65536usize;
        for module in self.modules.values() {
            let Some(java) = self.project.module(&module.directory) else {
                continue;
            };
            let mut pending = java
                .roots
                .iter()
                .filter(|r| {
                    r.kind == JavaRootKind::Source
                        && !r.test
                        && r.generated.is_none()
                        && module.owns_source_root(&r.path)
                })
                .map(|r| r.path.clone())
                .collect::<Vec<_>>();
            while let Some(dir) = pending.pop() {
                self.check()?;
                if !self.visible(&dir)
                    || !dir
                        .canonicalize()
                        .is_ok_and(|p| SanitizedPath::new(&p).as_path() == dir)
                {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    omitted += 1;
                    continue;
                };
                for entry in entries {
                    if paths.len() >= MAX_FILES || budget == 0 {
                        return Ok((paths, omitted + 1));
                    }
                    budget -= 1;
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    let path = entry.path();
                    if kind.is_dir() {
                        pending.push(path);
                    } else if kind.is_file()
                        && path.extension().is_some_and(|ext| ext == "java")
                        && self.visible(&path)
                        && let [owner] = self.project.owners(&path)
                        && owner.module == module.directory
                        && owner.kind == JavaPathKind::Root(JavaRootKind::Source)
                        && java
                            .roots
                            .iter()
                            .filter(|r| path.starts_with(&r.path))
                            .max_by_key(|r| r.path.components().count())
                            .is_some_and(|r| {
                                !r.test
                                    && r.generated.is_none()
                                    && r.kind == JavaRootKind::Source
                                    && module.owns_source_root(&r.path)
                            })
                    {
                        paths.insert(path, module.name.clone());
                    }
                }
            }
        }
        Ok((paths, omitted))
    }

    async fn request(&self) -> Result<(Request, usize)> {
        let (paths, mut omitted) = self.candidates()?;
        let mut pending = Vec::new();
        for path in paths.keys() {
            let relative = RelPath::new(
                path.strip_prefix(&self.project.root)?,
                self.snapshot.path_style(),
            )?;
            if self.snapshot.entry_for_path(&relative).is_none() {
                pending.push(Arc::from(relative));
            }
        }
        let mut snapshot = &self.snapshot;
        let refreshed;
        if !pending.is_empty() {
            self.check()?;
            let (done, receive) = futures::channel::oneshot::channel();
            self.scan
                .send(Scan {
                    paths: pending,
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!(stale()))?;
            refreshed = receive.await?;
            snapshot = &refreshed;
        }
        let mut files = Vec::new();
        let mut bytes = 0;
        for (path, module) in paths {
            self.check()?;
            let relative = RelPath::new(
                path.strip_prefix(&self.project.root)?,
                snapshot.path_style(),
            )?;
            if !graph::visible_source(snapshot, &self.settings, &self.project.root, &path)
                || !snapshot
                    .entry_for_path(&relative)
                    .is_some_and(|entry| entry.is_file() && !entry.is_ignored && !entry.is_hidden)
            {
                omitted += 1;
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .context(stale())?
                .to_owned();
            let read = || -> Result<String> {
                ensure!(
                    path.symlink_metadata()?.is_file()
                        && SanitizedPath::new(&path.canonicalize()?).as_path() == path,
                    "{}",
                    stale()
                );
                let file = std::fs::File::open(&path)?;
                ensure!(
                    spring::verified_handle(&file, &path, &self.fs)?,
                    "{}",
                    stale()
                );
                let mut content = String::new();
                std::io::Read::read_to_string(
                    &mut std::io::Read::take(file, 2 * 1024 * 1024 + 1),
                    &mut content,
                )?;
                ensure!(content.len() <= 2 * 1024 * 1024, "{}", stale());
                Ok(content.replace("\r\n", "\n").replace('\r', "\n"))
            };
            let Ok(content) = read() else {
                omitted += 1;
                continue;
            };
            bytes += content.len();
            if bytes > MAX_BYTES {
                omitted += 1;
                break;
            }
            let lines = content
                .split('\n')
                .map(|line| line.encode_utf16().count() as u32)
                .collect();
            files.push(File {
                id: files.len(),
                name,
                content,
                module,
                path,
                lines,
            });
        }
        let mut groups = Vec::new();
        let mut available = 16384usize;
        for module in self.modules.values() {
            let mut group = Group {
                own: Vec::new(),
                visible: Vec::new(),
            };
            for file in &files {
                if file.module == module.name {
                    group.own.push(file.id);
                }
                if self.beans.visible(&module.name, false, &file.module, false) {
                    group.visible.push(file.id);
                }
            }
            if group.own.is_empty() {
                continue;
            }
            if groups.len() >= 128 || group.visible.len() > available {
                omitted += 1;
                break;
            }
            available -= group.visible.len();
            groups.push(group);
        }
        Ok((Request { files, groups }, omitted))
    }

    async fn analyze(&self, request: &Request) -> Result<Reply> {
        self.check()?;
        let (mut child, _directory) = self.launch.start_reader(
            &self.project.root,
            &self.other_roots,
            "CloudReader.java",
            include_str!("CloudReader.java"),
            &self.lifetime,
        )?;
        let mut input = child.stdin.take().context(stale())?;
        let mut output = child.stdout.take().context(stale())?.take(MAX_REPLY + 1);
        for chunk in serde_json::to_vec(request)?.chunks(8192) {
            self.check()?;
            input.write_all(chunk).await?;
        }
        input.write_all(b"\n").await?;
        drop(input);
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await?;
        ensure!(
            bytes.len() as u64 <= MAX_REPLY && child.status().await?.success(),
            "Incomplete Cloud response"
        );
        self.check()?;
        serde_json::from_slice(&bytes)
            .ok()
            .context("Invalid Cloud response")
    }

    pub(super) async fn load(self) -> Result<Analysis> {
        let (request, mut omitted) = self.request().await?;
        let mut facts = Vec::new();
        if !request.groups.is_empty() {
            let reply = self
                .analyze(&request)
                .with_timeout(Duration::from_secs(45), &self.executor)
                .await??;
            omitted = omitted.saturating_add(reply.omitted);
            for declaration in reply.facts {
                if let Some(fact) = request.fact(declaration) {
                    facts.push(fact);
                } else {
                    omitted = omitted.saturating_add(1);
                }
            }
        }
        Ok(Analysis {
            beans: self.beans,
            facts,
            omitted,
            limited: omitted != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_references_are_not_partially_resolved() {
        let private = "Xy67".repeat(10);
        assert!(!public_path(&format!("/items/{private}/details")));
        assert!(!public_path("/items/{accessKey}"));
        assert!(!public_path("/query?user=0"));
        assert!(public_path("/stock/{sku}"));
        assert!(!service_expression(&format!(
            "${{inventory.service:{private}}}"
        )));
        assert!(!service_expression("${client.password:inventory}"));
        assert!(service_expression("${inventory.service:inventory}"));
    }
}
