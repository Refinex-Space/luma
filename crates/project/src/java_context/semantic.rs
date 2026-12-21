use super::{Batch, Fact, Operation, Query, Scope};
use crate::{
    Project,
    java_project::{JavaImportStatus, parse_java_uri},
    project_settings::ProjectSettings,
};
use gpui::{App, AppContext as _, AsyncApp, Context, Task, WeakEntity};
use language::{point_from_lsp, point_to_lsp};
use lsp::{
    LanguageServer, NumberOrString, OneOf, Position, Range, SymbolKind,
    request::{self, Request},
};
use serde_json::{Value, json};
use settings::Settings as _;
use std::{
    io::Read as _,
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use text::{Bias, Rope};
use util::paths::SanitizedPath;

type Outcome<T> = Result<T, &'static str>;

pub(super) fn collect(
    project: &mut Project,
    scope: Scope,
    query: Query,
    cx: &mut Context<Project>,
) -> Task<anyhow::Result<Batch>> {
    let server = match trusted_server(project, &scope, cx) {
        Ok(server) => server,
        Err(reason) => return Task::ready(Ok(Batch::unavailable(reason))),
    };
    if matches!(query.operation, Operation::Diagnostics | Operation::Unused) {
        return Task::ready(Ok(diagnostics(project, &scope, &query, &server, cx)));
    }
    let timeout = ProjectSettings::get_global(cx)
        .global_lsp_settings
        .get_request_timeout();
    let fs = project.fs().clone();
    cx.spawn(async move |project, cx| {
        let session = Session {
            project,
            scope,
            timeout,
            server,
            fs,
        };
        let result = session.query(&query, cx).await;
        if let Err(reason) = session.current(cx) {
            return Ok(Batch::unavailable(reason));
        }
        let mut batch = result.unwrap_or_else(Batch::unavailable);
        if let Some(&reason) = batch.reasons.iter().find(|reason| {
            matches!(
                **reason,
                "jdt_document_changed" | "jdt_changed" | "jdt_request_cancelled"
            )
        }) {
            return Ok(Batch::unavailable(reason));
        }
        if batch.rows.is_empty() && batch.reasons.is_empty() {
            batch.reasons.insert("no_semantic_match");
        }
        Ok(batch)
    })
}

fn trusted_server(project: &Project, scope: &Scope, cx: &mut App) -> Outcome<Arc<LanguageServer>> {
    if !project.is_local() || project.is_shared() || !scope.allows(&scope.path) {
        return Err("jdt_scope_unavailable");
    }
    let mut imports = project.java_projects_for_worktree(scope.tree);
    let (id, state) = imports.next().ok_or("jdt_unavailable")?;
    if imports.next().is_some() {
        return Err("jdt_ambiguous");
    }
    if state.status() != &JavaImportStatus::Ready
        || !state
            .snapshot()
            .zip(scope.model.as_ref())
            .is_some_and(|(current, selected)| {
                Arc::ptr_eq(current, selected) && current.root.as_ref() == scope.root
            })
    {
        return Err("java_import_not_ready");
    }
    let server = project
        .lsp_store()
        .update(cx, |store, cx| store.trusted_jdt(id, scope.tree, cx))
        .map_err(|_| "jdt_unavailable")?;
    if !server.is_connected() {
        return Err("jdt_unavailable");
    }
    if server
        .capabilities()
        .position_encoding
        .is_some_and(|encoding| encoding != lsp::PositionEncodingKind::UTF16)
    {
        return Err("jdt_unsupported_position_encoding");
    }
    Ok(server)
}

struct Session {
    project: WeakEntity<Project>,
    scope: Scope,
    server: Arc<LanguageServer>,
    timeout: Duration,
    fs: Arc<dyn fs::Fs>,
}

// Preserve URI strings until parse_java_uri has rejected wire-level aliases. JDT's
// type hierarchy also round-trips opaque handles and arrays of tags.
struct Wire<R>(PhantomData<R>);

impl<R: Request> Request for Wire<R> {
    type Params = Value;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = R::METHOD;
}

impl Session {
    fn current(&self, cx: &mut AsyncApp) -> Outcome<()> {
        self.project
            .update(cx, |project, cx| {
                let current = trusted_server(project, &self.scope, cx)?;
                if !Arc::ptr_eq(&current, &self.server) {
                    return Err("jdt_changed");
                }
                Ok(())
            })
            .map_err(|_| "jdt_changed")?
    }

    async fn request<R: Request + 'static>(
        &self,
        params: Value,
        cx: &mut AsyncApp,
    ) -> Outcome<Vec<Value>> {
        self.current(cx)?;
        self.server
            .request::<Wire<R>>(params, self.timeout)
            .await
            .into_response()
            .map(Option::unwrap_or_default)
            .map_err(|error| {
                match error
                    .downcast_ref::<lsp::ResponseError>()
                    .map(|error| error.code)
                {
                    Some(lsp::ResponseErrorCode::ContentModified) => "jdt_document_changed",
                    Some(lsp::ResponseErrorCode::MethodNotFound) => "jdt_method_unsupported",
                    Some(
                        lsp::ResponseErrorCode::ServerCancelled
                        | lsp::ResponseErrorCode::Other(lsp::error_codes::REQUEST_CANCELLED),
                    ) => "jdt_request_cancelled",
                    _ => "jdt_request_failed",
                }
            })
    }

    async fn document(&self, path: &Path, cx: &mut AsyncApp) -> Outcome<Rope> {
        self.current(cx)?;
        if !self.scope.allows(path) || !is_java(path) {
            return Err("java_document_unavailable");
        }
        let snapshot = self
            .project
            .update(cx, |project, cx| {
                let location = project
                    .find_project_path(path, cx)
                    .filter(|location| location.worktree_id == self.scope.tree)
                    .ok_or("java_document_unavailable")?;
                let Some(buffer) = project.get_open_buffer(&location, cx) else {
                    return Ok(None);
                };
                let buffer = buffer.read(cx);
                let store = project.lsp_store();
                let store = store.read(cx);
                let id = self.server.server_id();
                if buffer.is_dirty()
                    || buffer.has_conflict()
                    || (store
                        .language_server_ids_for_opened_buffer(buffer.remote_id())
                        .is_some_and(|ids| ids.contains(&id))
                        && store.current_document_version(buffer, id).is_none())
                {
                    return Err("jdt_document_changed");
                }
                Ok(Some(buffer.as_text_snapshot().as_rope().clone()))
            })
            .map_err(|_| "jdt_changed")??;
        if let Some(snapshot) = snapshot {
            return Ok(snapshot);
        }
        let fs = self.fs.clone();
        let path = path.to_owned();
        cx.background_spawn(async move { read_document(&path, &fs).await })
            .await
            .map_err(|_| "java_document_unavailable")
    }

    async fn query(&self, query: &Query, cx: &mut AsyncApp) -> Outcome<Batch> {
        let mut batch = Batch::default();
        let path = &self.scope.path;
        let capabilities = self.server.capabilities();
        if query.operation == Operation::Symbols {
            let name = query.name.as_deref();
            if name.is_some_and(|name| !qualified(name)) {
                return Err("java_identifier_required");
            }
            let (items, method) = if is_java(path) {
                if !enabled(capabilities.document_symbol_provider.as_ref()) {
                    return Err("jdt_document_symbols_unsupported");
                }
                let items = self
                    .request::<request::DocumentSymbolRequest>(document_params(path)?, cx)
                    .await?;
                (items, request::DocumentSymbolRequest::METHOD)
            } else {
                let name = name.ok_or("java_identifier_required")?;
                if !enabled(capabilities.workspace_symbol_provider.as_ref()) {
                    return Err("jdt_workspace_symbols_unsupported");
                }
                let items = self
                    .request::<request::WorkspaceSymbolRequest>(json!({"query":name}), cx)
                    .await?;
                (items, request::WorkspaceSymbolRequest::METHOD)
            };
            let scope = self.scope.clone();
            let name = name.map(str::to_owned);
            return Ok(cx
                .background_spawn(async move {
                    symbols(&scope, items, method, name.as_deref(), &mut batch);
                    batch
                })
                .await);
        }
        if !is_java(path) {
            return Err("java_source_file_required");
        }
        let position = self
            .scope
            .position(query)
            .map_err(|_| "java_position_required")?;
        let text = self.document(path, cx).await?;
        let offset = checked_offset(&text, position).ok_or("invalid_utf16_position")?;
        let spelling = spelling_at(&text, offset).ok_or("java_identifier_required")?;
        if query.name.as_deref().is_some_and(|name| name != spelling) {
            return Err("java_identifier_mismatch");
        }
        let mut params = document_params(path)?;
        params["position"] = json!(position);
        let impact = matches!(
            query.operation,
            Operation::SymbolImpact | Operation::RefactoringImpact
        );
        let mut definition = None;
        if impact {
            if enabled(capabilities.definition_provider.as_ref()) {
                let response = self
                    .request::<request::GotoDefinition>(params.clone(), cx)
                    .await;
                let unique = response.as_ref().is_ok_and(|items| items.len() == 1);
                let sites = self.sites(response, &mut batch);
                if unique && let [site] = sites.as_slice() {
                    definition = Some(site.clone());
                } else {
                    batch.reasons.insert("unique_local_definition_unresolved");
                }
                for site in sites {
                    if !batch.push(site.fact(
                        &self.scope,
                        "definition",
                        &spelling,
                        request::GotoDefinition::METHOD,
                    )) {
                        return Ok(batch);
                    }
                }
            } else {
                batch.reasons.insert("jdt_definition_unsupported");
            }
            batch.reasons.insert("dynamic_usages_unresolved");
        }
        if impact || query.operation == Operation::References {
            if enabled(capabilities.references_provider.as_ref()) {
                let mut references = params.clone();
                references["context"] = json!({"includeDeclaration":false});
                let response = self.request::<request::References>(references, cx).await;
                for site in self.sites(response, &mut batch) {
                    let mut fact = site.fact(
                        &self.scope,
                        "reference",
                        &spelling,
                        request::References::METHOD,
                    );
                    fact.related = definition.as_ref().map(Site::location);
                    if !batch.push(fact) {
                        return Ok(batch);
                    }
                }
            } else {
                batch.reasons.insert("jdt_references_unsupported");
            }
        }
        if impact || query.operation == Operation::Implementations {
            if matches!(
                capabilities.implementation_provider,
                Some(
                    lsp::ImplementationProviderCapability::Simple(true)
                        | lsp::ImplementationProviderCapability::Options(_)
                )
            ) {
                let response = self
                    .request::<request::GotoImplementation>(params.clone(), cx)
                    .await;
                let sites = self.sites(response, &mut batch);
                if !self
                    .implementations(sites, &spelling, definition.as_ref(), &mut batch, cx)
                    .await
                {
                    return Ok(batch);
                }
            } else {
                batch.reasons.insert("jdt_implementations_unsupported");
            }
        }
        if impact
            || matches!(
                query.operation,
                Operation::CallHierarchy | Operation::TypeHierarchy
            )
        {
            let calls = query.operation != Operation::TypeHierarchy;
            if calls
                && !matches!(
                    capabilities.call_hierarchy_provider,
                    Some(
                        lsp::CallHierarchyServerCapability::Simple(true)
                            | lsp::CallHierarchyServerCapability::Options(_)
                    )
                )
            {
                batch.reasons.insert("jdt_call_hierarchy_unsupported");
            } else if let Err(reason) = self.hierarchy(params, calls, &mut batch, cx).await {
                batch.reasons.insert(reason);
            }
        }
        if query.operation == Operation::RefactoringImpact
            && let Some(site) = definition
        {
            refactoring_steps(&self.scope, &site, &mut batch);
        }
        Ok(batch)
    }
}

fn enabled<T>(provider: Option<&OneOf<bool, T>>) -> bool {
    matches!(provider, Some(OneOf::Left(true) | OneOf::Right(_)))
}

fn is_java(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "java")
}

fn document_params(path: &Path) -> Outcome<Value> {
    let uri = lsp::Uri::from_file_path(path).map_err(|_| "invalid_java_uri")?;
    Ok(json!({"textDocument":{"uri":uri}}))
}

pub(super) async fn read_document(path: &Path, fs: &Arc<dyn fs::Fs>) -> anyhow::Result<Rope> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    anyhow::ensure!(SanitizedPath::new(&fs.canonicalize(path).await?).as_path() == path);
    let mut text = String::new();
    if fs.is_fake() {
        fs.open_sync(path)
            .await?
            .take(LIMIT + 1)
            .read_to_string(&mut text)?;
    } else {
        anyhow::ensure!(path.symlink_metadata()?.is_file());
        let mut file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        let actual = fs::FileHandle::current_path(&file, fs)?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.len() <= LIMIT
                && SanitizedPath::new(&actual).as_path() == path
        );
        (&mut file).take(LIMIT + 1).read_to_string(&mut text)?;
        anyhow::ensure!(
            metadata.len() == text.len() as u64
                && metadata.modified()? == file.metadata()?.modified()?
        );
    }
    anyhow::ensure!(text.len() as u64 <= LIMIT);
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    Ok(Rope::from(text.as_str()))
}

pub(super) fn checked_offset(text: &Rope, position: Position) -> Option<usize> {
    let point = point_from_lsp(position);
    (text.clip_point_utf16(point, Bias::Left) == point.0)
        .then(|| text.point_utf16_to_offset(point.0))
}

fn identifier_part(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '$' | '_')
}

fn identifier(value: &str) -> bool {
    value.len() <= 192
        && value.starts_with(|ch: char| ch.is_alphabetic() || matches!(ch, '$' | '_'))
        && value.chars().all(identifier_part)
}

fn qualified(value: &str) -> bool {
    value.len() <= 512 && value.split('.').all(identifier)
}

// Spelling is only a label at an already checked cursor. Identity and every
// relationship come from JDT, including for overloads and nested types.
fn spelling_at(text: &Rope, offset: usize) -> Option<String> {
    let prefix: Vec<_> = text
        .reversed_chars_at(offset)
        .take(193)
        .take_while(|ch| identifier_part(*ch))
        .collect();
    let name: String = prefix
        .into_iter()
        .rev()
        .chain(
            text.chars_at(offset)
                .take(193)
                .take_while(|ch| identifier_part(*ch)),
        )
        .collect();
    identifier(&name).then_some(name)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Site {
    path: PathBuf,
    range: Range,
}

fn range(value: &Value) -> Outcome<Range> {
    let range: Range = serde_json::from_value(value.clone()).map_err(|_| "jdt_invalid_range")?;
    if range.start >= range.end {
        return Err("jdt_invalid_range");
    }
    Ok(range)
}

fn within(outer: Range, inner: Range) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn local_path(raw: &str, root: &Path) -> Outcome<PathBuf> {
    parse_java_uri(raw)
        .filter(|uri| uri.scheme() == "file")
        .and_then(|uri| uri.to_file_path().ok())
        .filter(|path| path.starts_with(root))
        .ok_or("jdt_nonlocal_or_invalid_uri")
}

impl Site {
    fn parse(scope: &Scope, item: &Value) -> Outcome<Self> {
        let (uri, full, selection) = if item.get("targetUri").is_some() {
            (
                &item["targetUri"],
                &item["targetRange"],
                item.get("targetSelectionRange"),
            )
        } else {
            (&item["uri"], &item["range"], item.get("selectionRange"))
        };
        let path = local_path(uri.as_str().ok_or("jdt_invalid_uri")?, &scope.root)?;
        if !scope.allows(&path) {
            return Err("jdt_location_withheld");
        }
        Self::at(path, full, selection)
    }

    fn at(path: PathBuf, full: &Value, selection: Option<&Value>) -> Outcome<Self> {
        let full = range(full)?;
        let range = selection.map(range).transpose()?.unwrap_or(full);
        if !within(full, range) {
            return Err("jdt_invalid_range");
        }
        Ok(Self { path, range })
    }

    fn location(&self) -> (PathBuf, Range) {
        (self.path.clone(), self.range)
    }

    fn fact(&self, scope: &Scope, kind: &'static str, name: &str, method: &'static str) -> Fact {
        let mut fact =
            Fact::new(kind, name, self.path.clone(), "jdtls", "resolved").with("method", method);
        fact.module = scope.module(&self.path);
        fact.range = Some(self.range);
        fact
    }

    fn identifier(&self, text: &Rope) -> Option<String> {
        let start = checked_offset(text, self.range.start)?;
        let end = checked_offset(text, self.range.end)?;
        if end.checked_sub(start)? > 192 {
            return None;
        }
        let name: String = text.chunks_in_range(start..end).collect();
        identifier(&name).then_some(name)
    }
}

fn symbol_label(value: &Value) -> Outcome<&str> {
    value["name"]
        .as_str()
        .and_then(|name| name.split(['(', '<']).next())
        .map(str::trim)
        .filter(|name| qualified(name))
        .ok_or("jdt_symbol_label_withheld")
}

fn symbol_kind(value: &Value) -> Outcome<&'static str> {
    let kind: SymbolKind =
        serde_json::from_value(value["kind"].clone()).map_err(|_| "jdt_invalid_symbol_kind")?;
    Ok(match kind {
        SymbolKind::PACKAGE => "package",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::CLASS => "class",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::ENUM => "enum",
        SymbolKind::STRUCT => "struct",
        SymbolKind::ENUM_MEMBER => "enum_member",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::METHOD => "method",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::TYPE_PARAMETER => "type_parameter",
        _ => "other",
    })
}

fn symbols(
    scope: &Scope,
    mut items: Vec<Value>,
    method: &'static str,
    name: Option<&str>,
    batch: &mut Batch,
) {
    let mut seen = 0;
    while let Some(mut item) = items.pop() {
        seen += 1;
        if seen > 20_000 {
            batch.reasons.insert("jdt_symbol_limit");
            break;
        }
        if let Some(Value::Array(children)) = item.get_mut("children") {
            items.append(children);
        }
        let (label, kind) =
            match symbol_label(&item).and_then(|label| Ok((label, symbol_kind(&item)?))) {
                Ok(values) => values,
                Err(reason) => {
                    batch.reasons.insert(reason);
                    continue;
                }
            };
        let owner = item["containerName"]
            .as_str()
            .filter(|value| qualified(value));
        if let Some(name) = name
            && name != label
            && !owner.is_some_and(|owner| name == format!("{owner}.{label}"))
        {
            continue;
        }
        let site = if let Some(location) = item.get("location") {
            Site::parse(scope, location)
        } else if method == request::DocumentSymbolRequest::METHOD
            && item.get("selectionRange").is_some()
        {
            Site::at(
                scope.path.clone(),
                &item["range"],
                item.get("selectionRange"),
            )
        } else {
            Err("jdt_symbol_location_missing")
        };
        let site = match site {
            Ok(site) if site.path.starts_with(&scope.path) => site,
            Ok(_) => continue,
            Err(reason) => {
                batch.reasons.insert(reason);
                continue;
            }
        };
        let mut fact = site
            .fact(scope, "symbol", label, method)
            .with("symbol_kind", kind);
        if let Some(owner) = owner {
            fact = fact.with("owner", owner);
        }
        if !batch.push(fact) {
            break;
        }
    }
}

impl Session {
    fn sites(&self, response: Outcome<Vec<Value>>, batch: &mut Batch) -> Vec<Site> {
        let items = match response {
            Ok(items) => items,
            Err(reason) => {
                batch.reasons.insert(reason);
                return Vec::new();
            }
        };
        if items.len() > 10_000 {
            batch.reasons.insert("jdt_location_limit");
        }
        let mut sites = Vec::new();
        for item in items.into_iter().take(10_000) {
            match Site::parse(&self.scope, &item) {
                Ok(site) => sites.push(site),
                Err(reason) => {
                    batch.reasons.insert(reason);
                }
            }
        }
        sites.sort_unstable_by(|left, right| {
            (&left.path, left.range.start, left.range.end).cmp(&(
                &right.path,
                right.range.start,
                right.range.end,
            ))
        });
        sites.dedup();
        sites
    }

    async fn implementations(
        &self,
        sites: Vec<Site>,
        spelling: &str,
        definition: Option<&Site>,
        batch: &mut Batch,
        cx: &mut AsyncApp,
    ) -> bool {
        let mut document: Option<(PathBuf, Outcome<Rope>)> = None;
        let mut remaining = 32;
        for site in sites {
            if document.as_ref().is_none_or(|(path, _)| *path != site.path) && remaining > 0 {
                remaining -= 1;
                document = Some((site.path.clone(), self.document(&site.path, cx).await));
            }
            let name = document
                .as_ref()
                .filter(|(path, _)| path == &site.path)
                .and_then(|(_, result)| result.as_ref().ok())
                .and_then(|text| site.identifier(text));
            let mut fact = site
                .fact(
                    &self.scope,
                    "implementation",
                    name.as_deref().unwrap_or("implementation"),
                    request::GotoImplementation::METHOD,
                )
                .with("of", spelling);
            if name.is_none() {
                batch.reasons.insert("jdt_implementation_name_unresolved");
            }
            fact.related = definition.map(Site::location);
            if !batch.push(fact) {
                return false;
            }
        }
        true
    }

    async fn hierarchy(
        &self,
        params: Value,
        calls: bool,
        batch: &mut Batch,
        cx: &mut AsyncApp,
    ) -> Outcome<()> {
        let (roots, method, kind) = if calls {
            (
                self.request::<request::CallHierarchyPrepare>(params, cx)
                    .await?,
                request::CallHierarchyPrepare::METHOD,
                "call_root",
            )
        } else {
            // The pinned lsp-types exposes the request but omits typeHierarchyProvider.
            // Probe only this read operation, like the native type hierarchy picker.
            (
                self.request::<request::TypeHierarchyPrepare>(params, cx)
                    .await?,
                request::TypeHierarchyPrepare::METHOD,
                "type_root",
            )
        };
        let [item] = roots.as_slice() else {
            return Err(if roots.is_empty() {
                "jdt_hierarchy_unresolved"
            } else {
                "jdt_hierarchy_ambiguous"
            });
        };
        let root = hierarchy_site(&self.scope, item)?;
        let text = self.document(&root.path, cx).await?;
        if checked_offset(&text, root.range.start).is_none()
            || checked_offset(&text, root.range.end).is_none()
        {
            return Err("jdt_invalid_range");
        }
        let fact = root
            .fact(&self.scope, kind, symbol_label(item)?, method)
            .with("symbol_kind", symbol_kind(item)?);
        if !batch.push(fact) {
            return Ok(());
        }
        let params = json!({"item":item});
        for incoming in [true, false] {
            let (response, method, kind) = match (calls, incoming) {
                (true, true) => (
                    self.request::<request::CallHierarchyIncomingCalls>(params.clone(), cx)
                        .await,
                    request::CallHierarchyIncomingCalls::METHOD,
                    "incoming_call",
                ),
                (true, false) => (
                    self.request::<request::CallHierarchyOutgoingCalls>(params.clone(), cx)
                        .await,
                    request::CallHierarchyOutgoingCalls::METHOD,
                    "outgoing_call",
                ),
                (false, true) => (
                    self.request::<request::TypeHierarchySupertypes>(params.clone(), cx)
                        .await,
                    request::TypeHierarchySupertypes::METHOD,
                    "supertype",
                ),
                (false, false) => (
                    self.request::<request::TypeHierarchySubtypes>(params.clone(), cx)
                        .await,
                    request::TypeHierarchySubtypes::METHOD,
                    "subtype",
                ),
            };
            let results = match response {
                Ok(results) => results,
                Err(reason) => {
                    batch.reasons.insert(reason);
                    continue;
                }
            };
            for value in results {
                let other = if calls {
                    &value[if incoming { "from" } else { "to" }]
                } else {
                    &value
                };
                let target = match hierarchy_site(&self.scope, other)
                    .and_then(|site| Ok((site, symbol_label(other)?)))
                {
                    Ok(target) => target,
                    Err(reason) => {
                        batch.reasons.insert(reason);
                        continue;
                    }
                };
                let (target, label) = target;
                if !calls {
                    let mut fact = target.fact(&self.scope, kind, label, method);
                    fact.related = Some(root.location());
                    if !batch.push(fact) {
                        return Ok(());
                    }
                    continue;
                }
                let caller = if incoming { other } else { item };
                let caller_range = range(&caller["range"])?;
                let Some(sites) = value["fromRanges"]
                    .as_array()
                    .filter(|sites| !sites.is_empty())
                else {
                    batch.reasons.insert("jdt_call_site_missing");
                    continue;
                };
                for site in sites {
                    let Some(site) = range(site).ok().filter(|site| within(caller_range, *site))
                    else {
                        batch.reasons.insert("jdt_invalid_call_site");
                        continue;
                    };
                    let mut fact = target.fact(&self.scope, kind, label, method);
                    if incoming {
                        fact.range = Some(site);
                        fact.related = Some(root.location());
                    } else {
                        fact.related = Some((root.path.clone(), site));
                    }
                    if !batch.push(fact) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

fn hierarchy_site(scope: &Scope, item: &Value) -> Outcome<Site> {
    if item.get("selectionRange").is_none() || item.get("targetUri").is_some() {
        return Err("jdt_hierarchy_selection_missing");
    }
    Site::parse(scope, item)
}

fn refactoring_steps(scope: &Scope, definition: &Site, batch: &mut Batch) {
    batch.reasons.insert("refactoring_requires_manual_review");
    for (number, step) in [
        "confirm_declaration_overloads_and_overrides",
        "review_callers_injection_reflection_and_configuration",
        "open_java_refactoring_preview",
        "verify_file_versions_resource_changes_and_conflicts",
        "require_explicit_approval_before_applying",
        "verify_affected_modules_and_tests_with_permission",
        "review_transaction_undo_if_needed",
    ]
    .into_iter()
    .enumerate()
    {
        let mut fact = Fact::new(
            "refactoring_step",
            step,
            &definition.path,
            "luma.java_refactoring",
            "declared",
        )
        .with("step", (number + 1).to_string());
        fact.module = scope.module(&definition.path);
        fact.range = Some(definition.range);
        if !batch.push(fact) {
            break;
        }
    }
}

fn problem_id(code: Option<&NumberOrString>) -> Option<i32> {
    match code? {
        NumberOrString::Number(code) => Some(*code),
        NumberOrString::String(value) => value.parse().ok(),
    }
}

// These are Eclipse IProblem IDs. A missing use in a
// references query, or a generic Unnecessary tag, cannot establish this.
fn unused_kind(code: i32) -> Option<&'static str> {
    Some(match code {
        603979894 => "method",
        570425421 => "field",
        536870974 => "parameter",
        536870973 => "local",
        268435844 => "import",
        _ => return None,
    })
}

fn diagnostic_label(text: &Rope, range: Range, declaration: &str) -> Option<String> {
    let start = checked_offset(text, range.start)?;
    let end = checked_offset(text, range.end)?;
    if start >= end
        || text
            .reversed_chars_at(start)
            .next()
            .is_some_and(identifier_part)
    {
        return None;
    }
    if declaration == "import" {
        if end - start > 512 {
            return None;
        }
        let name: String = text.chunks_in_range(start..end).collect();
        return qualified(&name).then_some(name);
    }
    // Eclipse reports the entire parameter list for an unused method. Keep
    // only the identifier at its exact start, never the signature or a literal.
    let name: String = text
        .chars_at(start)
        .take(193)
        .take_while(|ch| identifier_part(*ch))
        .collect();
    (identifier(&name) && name.len() <= end - start).then_some(name)
}

fn diagnostics(
    project: &Project,
    scope: &Scope,
    query: &Query,
    server: &LanguageServer,
    cx: &App,
) -> Batch {
    let store = project.lsp_store();
    let store = store.read(cx);
    let mut batch = Batch::unavailable("jdt_published_diagnostics_only");
    let unused = query.operation == Operation::Unused;
    let position = query.line.and_then(|_| scope.position(query).ok());
    if position.is_some() && !is_java(&scope.path) {
        return Batch::unavailable("java_source_file_required");
    }
    let id = server.server_id();
    for location in store
        .java_inspection_paths()
        .into_iter()
        .filter(|location| location.worktree_id == scope.tree)
    {
        let path = scope.root.join(location.path.as_std_path());
        if !path.starts_with(&scope.path) || !scope.allows(&path) {
            continue;
        }
        let Some(buffer) = project.get_open_buffer(&location, cx) else {
            batch.reasons.insert("jdt_diagnostic_version_unavailable");
            continue;
        };
        let buffer = buffer.read(cx);
        // LspStore binds each published primary to the document version at arrival.
        // The cache may retain diagnostics from earlier edits or closed files.
        let Some((_, groups)) = store
            .jdt_code_action_tags(buffer)
            .into_iter()
            .find(|(server, _)| *server == id)
        else {
            batch.reasons.insert("jdt_diagnostic_version_unavailable");
            continue;
        };
        let text = buffer.as_text_snapshot().as_rope();
        if position.is_some_and(|point| checked_offset(text, point).is_none()) {
            return Batch::unavailable("invalid_utf16_position");
        }
        for (source, entry) in store.java_inspection_diagnostics(&location) {
            let diagnostic = &entry.diagnostic;
            if source != id || !groups.contains_key(&diagnostic.group_id) {
                batch.reasons.insert("jdt_diagnostic_version_unavailable");
                continue;
            }
            let code = problem_id(diagnostic.code.as_ref());
            let declaration = code.and_then(unused_kind);
            if unused && declaration.is_none() {
                continue;
            }
            let range = Range::new(
                point_to_lsp(entry.range.start.0),
                point_to_lsp(entry.range.end.0),
            );
            if range.start > range.end
                || checked_offset(text, range.start).is_none()
                || checked_offset(text, range.end).is_none()
            {
                batch.reasons.insert("jdt_invalid_range");
                continue;
            };
            if position.is_some_and(|position| position < range.start || position > range.end) {
                continue;
            }
            let problem = code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".into());
            let name = declaration.and_then(|kind| diagnostic_label(text, range, kind));
            let name = name.as_deref().or(declaration).unwrap_or(&problem);
            if let Some(filter) = &query.name
                && filter != name
                && filter != &problem
                && Some(filter.as_str()) != declaration
            {
                continue;
            }
            let severity = match diagnostic.severity {
                lsp::DiagnosticSeverity::ERROR => "error",
                lsp::DiagnosticSeverity::WARNING => "warning",
                lsp::DiagnosticSeverity::INFORMATION => "information",
                lsp::DiagnosticSeverity::HINT => "hint",
                _ => "unknown",
            };
            let mut fact = Fact::new(
                if unused { "unused" } else { "diagnostic" },
                name,
                &path,
                "jdtls",
                if declaration.is_some() {
                    "candidate"
                } else {
                    "declared"
                },
            )
            .with("method", "textDocument/publishDiagnostics")
            .with("problem_id", problem)
            .with("severity", severity);
            if let Some(kind) = declaration {
                fact = fact.with("symbol_kind", kind);
                batch.reasons.insert("implicit_usage_requires_review");
            }
            fact.range = Some(range);
            fact.module = scope.module(&path);
            if !batch.push(fact) {
                return batch;
            }
        }
    }
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        java_context::{Page, Session as ContextSession},
        lsp_store::OpenLspBufferHandle,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use fs::FakeFs;
    use futures::StreamExt as _;
    use gpui::{Entity, TestAppContext};
    use language::{Buffer, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use lsp::{
        FakeLanguageServer,
        notification::{DidOpenTextDocument, PublishDiagnostics},
    };
    use settings::SettingsStore;
    use util::path;

    fn span(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    #[test]
    fn only_complete_utf16_positions_and_identifier_selections_are_accepted() {
        let text = Rope::from("😀 示例调用(参数)\nnext");
        assert_eq!(checked_offset(&text, Position::new(0, 1)), None);
        assert_eq!(checked_offset(&text, Position::new(0, 64)), None);
        assert_eq!(checked_offset(&text, Position::new(2, 0)), None);
        let offset = checked_offset(&text, Position::new(0, 5)).expect("inside method");
        assert_eq!(spelling_at(&text, offset).as_deref(), Some("示例调用"));
        let site = |range| Site {
            path: PathBuf::new(),
            range,
        };
        assert_eq!(
            site(span(0, 3, 7)).identifier(&text).as_deref(),
            Some("示例调用")
        );
        assert_eq!(site(span(0, 3, 11)).identifier(&text), None);
        assert_eq!(site(span(0, 1, 7)).identifier(&text), None);
        assert!(
            Site::at(
                PathBuf::new(),
                &json!(span(0, 3, 7)),
                Some(&json!(span(0, 3, 8)))
            )
            .is_err()
        );
        assert_eq!(
            symbol_label(&json!({"name":"message(int) : String"})),
            Ok("message")
        );
        assert!(symbol_label(&json!({"name":"user value = 42"})).is_err());
    }

    #[test]
    fn java_context_never_resolves_archive_or_ambiguous_wire_uris() {
        let root = Path::new(path!("/app"));
        assert_eq!(
            local_path(uri("Api.java").as_str(), root),
            Ok(root.join("src/Api.java"))
        );
        for raw in [
            "file://localhost/app/src/Api.java",
            "file:////host/app/src/Api.java",
            "file:///app/src/%2E%2E/src/Api.java",
            "file:///app/src/%5cApi.java",
            "file:///app/src/Api.java?name=value",
            "file:///app/secret.properties",
            "file:///app2/src/Api.java",
            "jdt://contents/archive.jar/demo/Api.class?=app",
        ] {
            assert!(local_path(raw, root).is_err(), "{raw}");
        }
    }

    #[test]
    fn unused_reports_require_a_known_compiler_id() {
        for code in [
            NumberOrString::Number(603979894),
            NumberOrString::String("603979894".into()),
        ] {
            assert_eq!(
                problem_id(Some(&code)).and_then(unused_kind),
                Some("method")
            );
        }
        assert_eq!(problem_id(None), None);
        assert_eq!(
            problem_id(Some(&NumberOrString::String("unused method".into()))),
            None
        );
        assert_eq!(unused_kind(42), None);
        let text = Rope::from("未用(String 参数)");
        assert_eq!(
            diagnostic_label(&text, span(0, 0, 13), "method").as_deref(),
            Some("未用")
        );
        assert_eq!(diagnostic_label(&text, span(0, 1, 13), "method"), None);
        assert_eq!(diagnostic_label(&text, span(0, 0, 1), "method"), None);
    }

    fn uri(file: &str) -> lsp::Uri {
        lsp::Uri::from_file_path(Path::new(path!("/app/src")).join(file)).expect("fixture URI")
    }

    struct Fixture {
        project: Entity<Project>,
        server: FakeLanguageServer,
        buffer: Entity<Buffer>,
        handle: OpenLspBufferHandle,
        version: i32,
    }

    async fn fixture(cx: &mut TestAppContext) -> Fixture {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/app"));
        fs.insert_tree(
            root,
            json!({"src": {
                "Api.java": "class Api {\n  private void work() {}\n  String lure = \"work\";\n}\n",
                "Client.java": "class Client {\n  void run() { api.work(); }\n}\n",
                "Worker.java": "class Worker {}\n",
                "Unrelated.java": "class Unrelated { void work() {} }\n",
                ".Private.java": "class Private {}\n",
            }}),
        )
        .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (tree, worktrees, mut servers) = project.read_with(cx, |project, cx| {
            project.languages().add(Arc::new(Language::new(LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher { path_suffixes: vec!["java".into()], ..Default::default() }),
                ..Default::default()
            }, None)));
            let servers = project.languages().register_fake_lsp("Java", FakeLspAdapter {
                name: "jdtls",
                initializer: Some(Box::new(|server| {
                    server.set_request_handler::<request::ExecuteCommand, _, _>(|params, _| {
                        let value = match params.command.as_str() {
                            "java.project.getAll" => json!([lsp::Uri::from_file_path(path!("/app")).expect("fixture URI")]),
                            "java.project.listSourcePaths" => json!({"status":true,"data":[{"projectName":"app","path":path!("/app/src")}]}),
                            "java.project.getSettings" => json!({
                                "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                                "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":path!("/app/src")}]
                            }),
                            other => panic!("unexpected server command {other}"),
                        };
                        async move { Ok(Some(value)) }
                    });
                })),
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(lsp::TextDocumentSyncKind::INCREMENTAL)),
                    references_provider: Some(OneOf::Left(true)),
                    document_symbol_provider: Some(OneOf::Left(true)),
                    call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                    ..LanguageServer::full_capabilities()
                },
                ..Default::default()
            });
            (project.worktrees(cx).next().expect("tree").read(cx).id(), project.worktree_store(), servers)
        });
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &worktrees,
                        collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                        cx,
                    )
                });
        });
        let (buffer, handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(root.join("src/Api.java"), cx)
            })
            .await
            .expect("registered Java source");
        let mut server = servers.next().await.expect("JDT");
        let version = server
            .receive_notification::<DidOpenTextDocument>()
            .await
            .text_document
            .version;
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        project.read_with(cx, |project, _| {
            assert_eq!(
                project.java_project(tree).expect("import").status(),
                &JavaImportStatus::Ready
            )
        });
        Fixture {
            project,
            server,
            buffer,
            handle,
            version,
        }
    }

    async fn page(project: &Entity<Project>, query: Query, cx: &mut TestAppContext) -> Page {
        let session = ContextSession::new(project);
        cx.update(|cx| session.query(query, cx))
            .await
            .expect("read-only page")
    }

    fn at_method(operation: Operation) -> Query {
        Query {
            line: Some(1),
            column: Some(15),
            ..Query::new(operation, "app/src/Api.java".into())
        }
    }

    #[gpui::test]
    async fn jdt_context_symbols_and_types_do_not_disclose_private_or_binary_candidates(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        let server = &fixture.server;
        server.set_request_handler::<Wire<request::DocumentSymbolRequest>, _, _>(
            |params, _| async move {
                assert_eq!(params["textDocument"]["uri"], json!(uri("Api.java")));
                Ok(Some(vec![json!({
                    "name":"Api", "kind":5, "range":span(0,0,11), "selectionRange":span(0,6,9),
                    "children":[{
                        "name":"work()","kind":6,"range":span(1,2,24),"selectionRange":span(1,15,19),
                        "detail":"not an exported signature"
                    }]
                })]))
            },
        );
        let mut query = Query::new(Operation::Symbols, "app/src/Api.java".into());
        query.name = Some("work".into());
        let methods = page(&fixture.project, query, cx).await;
        assert_eq!(methods.records.len(), 1);
        let method = methods.records.first().expect("nested symbol");
        assert_eq!(method.name, "work");
        assert_eq!(method.site.range, Some(span(1, 15, 19)));
        server.set_request_handler::<Wire<request::WorkspaceSymbolRequest>, _, _>(
            |params, _| async move {
                assert_eq!(params["query"], "demo.Api");
                let symbol = |uri: lsp::Uri, name: &str| {
                    json!({
                        "name":name,"kind":5,"containerName":"demo",
                        "location":{"uri":uri,"range":span(0,6,9)}
                    })
                };
                Ok(Some(vec![
                    symbol(uri("Api.java"), "Api"),
                    symbol(uri("Unrelated.java"), "ApiTest"),
                    symbol(uri(".Private.java"), "Api"),
                    symbol(
                        "jdt://contents/archive.jar/demo/Api.class?=app"
                            .parse()
                            .expect("archive"),
                        "Api",
                    ),
                ]))
            },
        );
        let mut query = Query::new(Operation::Symbols, "app".into());
        query.name = Some("demo.Api".into());
        let classes = page(&fixture.project, query, cx).await;
        assert_eq!(classes.records.len(), 1);
        let class = classes.records.first().expect("local class");
        assert_eq!(class.name, "Api");
        assert_eq!(class.site.path, "app/src/Api.java");

        server.set_request_handler::<Wire<request::TypeHierarchyPrepare>, _, _>(|_, _| async {
            Ok(Some(vec![json!({
                "name":"Api","kind":5,"uri":uri("Api.java"),"range":span(0,0,11),
                "selectionRange":span(0,6,9),"tags":[],"data":{"element":"opaque-handle"}
            })]))
        });
        server.set_request_handler::<Wire<request::TypeHierarchySupertypes>, _, _>(|_, _| async {
            Ok(None)
        });
        server.set_request_handler::<Wire<request::TypeHierarchySubtypes>, _, _>(
            |params, _| async move {
                assert_eq!(params["item"]["tags"], json!([]));
                assert_eq!(params["item"]["data"]["element"], "opaque-handle");
                Ok(Some(vec![json!({
                    "name":"Worker","kind":5,"uri":uri("Worker.java"),"range":span(0,0,15),
                    "selectionRange":span(0,6,12),"detail":"sensitive details"
                })]))
            },
        );
        let types = page(
            &fixture.project,
            Query {
                line: Some(0),
                column: Some(6),
                ..Query::new(Operation::TypeHierarchy, class.site.path.clone())
            },
            cx,
        )
        .await;
        assert_eq!(types.records.len(), 2);
        let child = types
            .records
            .iter()
            .find(|item| item.kind == "subtype")
            .expect("subtype");
        assert_eq!(child.name, "Worker");
        assert_eq!(
            child.related.as_ref().and_then(|site| site.range),
            Some(span(0, 6, 9))
        );
        let payload = serde_json::to_string(&(types, methods, classes)).expect("serializable");
        for secret in [
            "opaque-handle",
            "sensitive details",
            "not an exported signature",
            "archive.jar",
            "Private",
        ] {
            assert!(!payload.contains(secret));
        }
    }

    #[gpui::test]
    async fn jdt_context_overloads_and_hierarchy_retain_only_authorized_locations(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        let server = &fixture.server;
        server.set_request_handler::<Wire<request::GotoDefinition>, _, _>(|_, _| async {
            Ok(Some(vec![
                json!({"uri":uri("Api.java"),"range":span(1,15,19)}),
            ]))
        });
        server.set_request_handler::<Wire<request::References>, _, _>(|params, _| async move {
            assert_eq!(params["position"], json!(Position::new(1, 15)));
            assert_eq!(params["context"]["includeDeclaration"], false);
            Ok(Some(vec![
                json!({"uri":uri("Client.java"),"range":span(1,19,23)}),
                json!({"uri":uri("Client.java"),"range":span(1,19,23)}),
                json!({"uri":uri(".Private.java"),"range":span(0,6,13)}),
                json!({"uri":"file:///app/src/../src/Unrelated.java","range":span(0,6,15)}),
                json!({"uri":"jdt://contents/archive.jar/demo/Api.class?=app","range":span(0,6,9)}),
            ]))
        });
        server.set_request_handler::<Wire<request::GotoImplementation>, _, _>(|_, _| async {
            Ok(Some(vec![
                json!({"uri":uri("Worker.java"), "range":span(0,6,12)}),
            ]))
        });
        server.set_request_handler::<Wire<request::CallHierarchyPrepare>, _, _>(|_, _| async {
            Ok(Some(vec![json!({"uri":uri("Api.java"),"name":"work() : void","kind":6,"range":span(1,2,24),"selectionRange":span(1,15,19),"data":{"opaque":"local-only"}})]))
        });
        server.set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(|params, _| async move {
            assert_eq!(params["item"]["data"]["opaque"], "local-only");
            Ok(Some(vec![json!({"from":{"uri":uri("Client.java"),"name":"run() : void","kind":6,"range":span(1,2,28),"selectionRange":span(1,19,23)},"fromRanges":[span(1,19,23),span(2,0,1)]})]))
        });
        server.set_request_handler::<Wire<request::CallHierarchyOutgoingCalls>, _, _>(
            |_, _| async { Ok(None) },
        );
        let result = page(
            &fixture.project,
            at_method(Operation::RefactoringImpact),
            cx,
        )
        .await;
        let rows = |kind| result.records.iter().filter(move |row| row.kind == kind);
        assert_eq!(rows("reference").count(), 1);
        let caller = rows("incoming_call").next().expect("incoming call");
        assert_eq!(caller.name, "run");
        assert_eq!(caller.site.range, Some(span(1, 19, 23)));
        assert_eq!(
            caller.related.as_ref().and_then(|site| site.range),
            Some(span(1, 15, 19))
        );
        assert_eq!(
            rows("implementation").next().expect("implementation").name,
            "Worker"
        );
        assert!(
            rows("refactoring_step")
                .any(|step| step.name == "require_explicit_approval_before_applying")
        );
        assert!(result.reasons.contains("jdt_invalid_call_site"));
        assert!(!fixture.buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
        let payload = serde_json::to_string(&result).expect("serializable");
        for text in [
            "Unrelated",
            "Private",
            "local-only",
            "archive.jar",
            "file:",
            "String lure",
        ] {
            assert!(!payload.contains(text));
        }
        server.set_request_handler::<Wire<request::GotoDefinition>, _, _>(|_, _| async {
            Ok(Some(vec![
                json!({"uri":uri("Api.java"),"range":span(1,15,19)}),
                json!({"uri":uri(".Private.java"),"range":span(0,6,13)}),
            ]))
        });
        let ambiguous = page(
            &fixture.project,
            at_method(Operation::RefactoringImpact),
            cx,
        )
        .await;
        assert!(
            ambiguous
                .reasons
                .contains("unique_local_definition_unresolved")
        );
        assert!(
            !ambiguous
                .records
                .iter()
                .any(|row| row.kind == "refactoring_step")
        );
        let mut mismatch = at_method(Operation::References);
        mismatch.name = Some("unrelated".into());
        let result = page(&fixture.project, mismatch, cx).await;
        assert!(result.records.is_empty() && result.reasons.contains("java_identifier_mismatch"));
    }

    #[gpui::test]
    async fn jdt_context_does_not_export_messages_or_reuse_old_diagnostics(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        let diagnostic = |code| lsp::Diagnostic {
            code: Some(NumberOrString::Number(code)),
            range: span(1, 15, 21),
            source: Some("Java".into()),
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            message: "private report body".into(),
            data: Some(json!({"value":"private diagnostic payload"})),
            tags: Some(vec![lsp::DiagnosticTag::UNNECESSARY]),
            ..Default::default()
        };
        fixture
            .server
            .notify::<PublishDiagnostics>(lsp::PublishDiagnosticsParams {
                uri: uri("Api.java"),
                version: Some(fixture.version),
                diagnostics: vec![diagnostic(603979894), diagnostic(42)],
            });
        cx.run_until_parked();
        let unused = Query::new(Operation::Unused, "app".into());
        let result = page(&fixture.project, unused.clone(), cx).await;
        assert_eq!(result.records.len(), 1);
        let method = result.records.first().expect("unused method");
        assert_eq!(method.name, "work");
        assert_eq!(method.confidence, "candidate");
        assert_eq!(
            method.detail.get("symbol_kind").map(String::as_str),
            Some("method")
        );
        let result = page(
            &fixture.project,
            Query::new(Operation::Diagnostics, "app".into()),
            cx,
        )
        .await;
        assert_eq!(result.records.len(), 2);
        assert!(
            !serde_json::to_string(&result)
                .expect("serializable")
                .contains("private")
        );
        drop(fixture.handle);
        cx.run_until_parked();
        assert!(page(&fixture.project, unused, cx).await.records.is_empty());
    }
}
