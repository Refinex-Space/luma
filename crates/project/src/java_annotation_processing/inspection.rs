use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read as _};
use util::paths::SanitizedPath;

pub(crate) fn regular_path(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|info| info.is_file())
        && path
            .canonicalize()
            .is_ok_and(|real| SanitizedPath::new(&real).as_path() == path)
}

fn source(scope: &Scope, path: &Path) -> Result<(String, [u8; 32])> {
    const MAX: u64 = 4 * 1024 * 1024;
    let message = i18n::t("This Java file is unavailable or no longer matches the project.");
    ensure!(
        scope.allows(path) && regular_path(path) && path.extension().is_some_and(|e| e == "java"),
        "{message}"
    );
    let mut file = File::open(path).ok().context(message)?;
    let info = file.metadata()?;
    let current = fs::FileHandle::current_path(&file, &scope.fs)
        .ok()
        .context(message)?;
    ensure!(
        info.is_file() && info.len() <= MAX && SanitizedPath::new(&current).as_path() == path,
        "{message}"
    );
    let mut bytes = Vec::new();
    (&mut file).take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == info.len() && info.modified()? == file.metadata()?.modified()?,
        "{message}"
    );
    let digest = Sha256::digest(&bytes).into();
    let text = String::from_utf8(bytes).ok().context(message)?;
    Ok((
        text.trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n"),
        digest,
    ))
}

fn symbol_rows(
    symbols: &[lsp::DocumentSymbol],
    parent: &str,
    generated: bool,
    depth: usize,
    links: &mut Vec<(RowKind, String, lsp::Range)>,
) {
    if depth > 40 {
        return;
    }
    for item in symbols {
        if links.len() >= 2048 {
            return;
        }
        let label = if parent.is_empty() {
            item.name.clone()
        } else {
            format!("{parent}.{}", item.name)
        };
        if label.len() > 1024 || label.chars().any(char::is_control) {
            continue;
        }
        // Match JDTUtils.isGenerated on document symbols. Generated getters
        // often share their complete range with the original field's name.
        let synthetic = item.selection_range == item.range
            || item.selection_range.start == item.selection_range.end;
        if generated || synthetic {
            let kind = match item.kind {
                lsp::SymbolKind::CLASS
                | lsp::SymbolKind::ENUM
                | lsp::SymbolKind::INTERFACE
                | lsp::SymbolKind::STRUCT
                    if generated || depth > 0 =>
                {
                    Some(RowKind::GeneratedType)
                }
                lsp::SymbolKind::METHOD | lsp::SymbolKind::CONSTRUCTOR => {
                    Some(RowKind::GeneratedMember)
                }
                _ => None,
            };
            if let Some(kind) = kind {
                links.push((kind, label.clone(), item.selection_range));
            }
        }
        if let Some(nested) = item.children.as_deref() {
            symbol_rows(nested, &label, generated, depth + 1, links);
        }
    }
}

fn enclosing_type(
    symbols: &[lsp::DocumentSymbol],
    cursor: lsp::Position,
    depth: usize,
) -> Option<lsp::Position> {
    if depth > 40 {
        return None;
    }
    let mut types = symbols.iter().filter(|s| {
        matches!(
            s.kind,
            lsp::SymbolKind::CLASS
                | lsp::SymbolKind::STRUCT
                | lsp::SymbolKind::INTERFACE
                | lsp::SymbolKind::ENUM
        ) && s.range.start <= cursor
            && cursor < s.range.end
    });
    let symbol = types.next()?;
    if types.next().is_some() {
        return None;
    }
    Some(
        symbol
            .children
            .as_deref()
            .and_then(|items| enclosing_type(items, cursor, depth + 1))
            .unwrap_or(symbol.selection_range.start),
    )
}

#[derive(Debug, serde::Serialize, Deserialize)]
struct Target {
    uri: String,
    range: lsp::Range,
    #[serde(rename = "selectionRange", default)]
    selection_range: Option<lsp::Range>,
}

struct Implementations;
impl lsp::request::Request for Implementations {
    type Params = Value;
    type Result = Option<Vec<Target>>;
    const METHOD: &'static str = "textDocument/implementation";
}
struct Definitions;
impl lsp::request::Request for Definitions {
    type Params = Value;
    type Result = Option<Vec<Target>>;
    const METHOD: &'static str = "textDocument/definition";
}
struct Hierarchy;
impl lsp::request::Request for Hierarchy {
    type Params = Value;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = "textDocument/prepareTypeHierarchy";
}
struct Parents;
impl lsp::request::Request for Parents {
    type Params = Value;
    type Result = Option<Vec<Target>>;
    const METHOD: &'static str = "typeHierarchy/supertypes";
}

async fn related(
    scope: &Scope,
    document: &Value,
    cursor: lsp::Position,
    symbols: &[lsp::DocumentSymbol],
    generated: bool,
) -> Result<Vec<Target>> {
    let params = |position: lsp::Position| json!({"textDocument":document,"position":position});
    let timeout = Duration::from_secs(5);
    let owner = enclosing_type(symbols, cursor, 0);
    if !generated {
        let mut found = scope
            .server
            .request::<Implementations>(params(cursor), timeout)
            .await
            .into_response()?
            .unwrap_or_default();
        if found.is_empty()
            && let Some(name) = owner
            && name != cursor
        {
            found = scope
                .server
                .request::<Implementations>(params(name), timeout)
                .await
                .into_response()?
                .unwrap_or_default();
        }
        return Ok(found);
    }
    let mut found = scope
        .server
        .request::<Definitions>(params(cursor), timeout)
        .await
        .into_response()?
        .unwrap_or_default();
    if let Some(name) = owner {
        let items = scope
            .server
            .request::<Hierarchy>(params(name), timeout)
            .await
            .into_response()?
            .unwrap_or_default();
        if let [item] = items.as_slice() {
            found.extend(
                scope
                    .server
                    .request::<Parents>(json!({"item":item}), timeout)
                    .await
                    .into_response()?
                    .unwrap_or_default(),
            );
        }
    }
    Ok(found)
}

fn relative<'a>(scope: &Scope, path: &'a Path) -> &'a Path {
    path.strip_prefix(&scope.module).unwrap_or(path)
}

impl ProcessingReport {
    pub(super) fn link(
        &mut self,
        scope: &Scope,
        kind: RowKind,
        title: String,
        path: PathBuf,
        range: lsp::Range,
    ) -> bool {
        if self.rows.len() >= 8192 || range.end < range.start || !scope.allows(&path) {
            self.incomplete = true;
            return false;
        }
        if !self.files.contains_key(&path) {
            let Ok((_, digest)) = source(scope, &path) else {
                self.incomplete = true;
                return false;
            };
            self.files.insert(path.clone(), digest);
        }
        let detail = format!(
            "{}:{}",
            relative(scope, &path).display(),
            range.start.line.saturating_add(1)
        );
        self.rows.push(ProcessingRow {
            kind,
            title,
            detail,
            location: Some(ProcessingLocation { path, range }),
        });
        true
    }

    async fn semantics(
        &mut self,
        scope: &Scope,
        path: &Path,
        position: text::PointUtf16,
    ) -> Result<()> {
        let generated = scope.model.generated_java_root(path).is_some();
        let document =
            json!({"uri":lsp::Uri::from_file_path(path).ok().context("Invalid Java document")?});
        let params = serde_json::from_value(json!({"textDocument":document}))?;
        let response = scope
            .server
            .request::<lsp::request::DocumentSymbolRequest>(params, Duration::from_secs(5))
            .await
            .into_response()?;
        let Some(lsp::DocumentSymbolResponse::Nested(symbols)) = response else {
            anyhow::bail!("Missing JDT symbol hierarchy")
        };
        let mut links = Vec::new();
        symbol_rows(&symbols, "", generated, 0, &mut links);
        self.incomplete |= links.len() >= 2048;
        for (kind, title, range) in links {
            self.link(scope, kind, title, path.to_owned(), range);
        }
        let mut seen = BTreeSet::new();
        let cursor = language::point_to_lsp(position);
        let targets = related(scope, &document, cursor, &symbols, generated).await?;
        self.incomplete |= targets.len() > 128;
        for target in targets.into_iter().take(128) {
            let Some(other) = crate::java_project::parse_java_uri(&target.uri)
                .and_then(|uri| uri.to_file_path().ok())
            else {
                continue;
            };
            let [owner] = scope.model.owners(&other) else {
                continue;
            };
            if owner.module != scope.module
                || owner.kind != JavaPathKind::Root(JavaRootKind::Source)
                || scope.model.generated_java_root(&other).is_some() == generated
            {
                continue;
            }
            let range = target.selection_range.unwrap_or(target.range);
            if !seen.insert((other.clone(), range.start)) {
                continue;
            }
            if generated {
                self.link(
                    scope,
                    RowKind::Origin,
                    i18n::t("Source declaration").into(),
                    other,
                    range,
                );
            } else {
                self.link(
                    scope,
                    RowKind::GeneratedType,
                    i18n::t("Generated implementation").into(),
                    other,
                    range,
                );
            }
        }
        Ok(())
    }
}

impl Project {
    pub fn java_processing_report(
        &mut self,
        path: PathBuf,
        position: text::PointUtf16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<ProcessingReport>>> {
        let scope = match Scope::new(self, &path, cx) {
            Ok(scope) => scope,
            Err(e) => return Task::ready(Err(e)),
        };
        cx.spawn(async move |project, cx| {
            let result = cx
                .background_spawn(async move {
                    let (_, digest) = source(&scope, &path)?;
                    let module = scope
                        .model
                        .module(&scope.module)
                        .context("Missing Java module")?;
                    let mut report = ProcessingReport {
                        module: module.name.clone().unwrap_or_else(|| {
                            module
                                .directory
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string()
                        }),
                        source_set: scope.root.source_set.clone().unwrap_or_else(|| {
                            if scope.root.test { "test" } else { "main" }.into()
                        }),
                        build: module.kind,
                        rows: Vec::new(),
                        incomplete: false,
                        origin: Some(Origin {
                            source: path.clone(),
                            tree: scope.tree,
                            server: scope.server.server_id(),
                            snapshot: Arc::downgrade(&scope.model),
                            revision: scope.revision,
                        }),
                        files: BTreeMap::from([(path.clone(), digest)]),
                    };
                    report.configuration(&scope, module).await;
                    for range in &scope.diagnostics {
                        // JDT cannot attribute every compiler error to a processor.
                        report.link(
                            &scope,
                            RowKind::Diagnostic,
                            i18n::t("JDT error · open the source for details").into(),
                            path.clone(),
                            *range,
                        );
                    }
                    if report.semantics(&scope, &path, position).await.is_err() {
                        report.incomplete = true;
                        report.issue(
                            i18n::t("JDT symbols unavailable"),
                            i18n::t("Wait for indexing and refresh."),
                        );
                    }
                    report.outputs(&scope, module);
                    ensure!(
                        source(&scope, &path)?.1 == digest,
                        "{}",
                        i18n::t("The project changed. Refresh annotation processing.")
                    );
                    anyhow::Ok(Arc::new(report))
                })
                .await?;
            project.update(cx, |project, cx| {
                ensure!(
                    project.processing_report_current(&result, cx),
                    "{}",
                    i18n::t("The project changed. Refresh annotation processing.")
                );
                let origin = result.origin.as_ref().context("Missing source")?;
                project.lsp_store().update(cx, |store, cx| {
                    store.trusted_jdt(origin.server, origin.tree, cx)
                })?;
                Ok(result)
            })?
        })
    }

    pub fn open_processing_location(
        &mut self,
        report: &Arc<ProcessingReport>,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        let report = report.clone();
        cx.spawn(async move |project, cx| {
            let stale = i18n::t("The project changed. Refresh annotation processing.");
            let target = report
                .rows
                .get(index)
                .and_then(|row| row.location.as_ref())
                .context(stale)?;
            let origin = report.origin.as_ref().context(stale)?;
            let validate = |project: &Project, cx: &mut App| -> Result<Scope> {
                ensure!(
                    project.processing_report_current(&report, cx)
                        && !dirty(project, &target.path, cx),
                    "{stale}"
                );
                let scope = Scope::new(project, &origin.source, cx)?;
                ensure!(scope.allows(&target.path), "{stale}");
                Ok(scope)
            };
            let scope = project.update(cx, |p, cx| validate(p, cx))??;
            let read = {
                let source_path = origin.source.clone();
                let path = target.path.clone();
                let expected = *report.files.get(&path).context(stale)?;
                let original = *report.files.get(&source_path).context(stale)?;
                move |scope: Scope| {
                    let source_path = source_path.clone();
                    let path = path.clone();
                    async move {
                        let (text, digest) = source(&scope, &path)?;
                        ensure!(
                            digest == expected
                                && (source_path == path
                                    || source(&scope, &source_path)?.1 == original),
                            "{stale}"
                        );
                        anyhow::Ok(text)
                    }
                }
            };
            cx.background_spawn(read(scope)).await?;
            let buffer = project
                .update(cx, |p, cx| {
                    validate(p, cx)?;
                    anyhow::Ok(p.open_local_buffer(&target.path, cx))
                })??
                .await?;
            let (scope, snapshot, version) = project.update(cx, |p, cx| {
                let scope = validate(p, cx)?;
                let doc = buffer.read(cx);
                anyhow::Ok((scope, doc.snapshot(), doc.version()))
            })??;
            let check = read(scope);
            cx.background_spawn(async move {
                ensure!(snapshot.text() == check.await?, "{stale}");
                anyhow::Ok(())
            })
            .await?;
            project.update(cx, |p, cx| {
                validate(p, cx)?;
                let doc = buffer.read(cx);
                ensure!(
                    version == doc.version()
                        && !doc.is_dirty()
                        && !doc.has_conflict()
                        && doc.file().is_some_and(|file| !file.is_private()
                            && file
                                .as_local()
                                .is_some_and(|f| f.abs_path(cx) == target.path)),
                    "{stale}"
                );
                let point = |p: lsp::Position| text::PointUtf16::new(p.line, p.character);
                let start = point(target.range.start);
                let end = point(target.range.end);
                ensure!(
                    start <= end
                        && doc.clip_point_utf16(text::Unclipped(start), text::Bias::Left) == start
                        && doc.clip_point_utf16(text::Unclipped(end), text::Bias::Left) == end,
                    "{stale}"
                );
                let range = doc.anchor_after(start)..doc.anchor_before(end);
                Ok(crate::Location {
                    buffer: buffer.clone(),
                    range,
                })
            })?
        })
    }
}
