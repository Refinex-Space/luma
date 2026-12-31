mod impact;

use super::{Access, Batch, Fact, Operation, Query, Scope};
pub(super) use crate::java_project::source::{checked_offset, read_document};
use crate::{
    Project,
    java_project::{JavaSemanticState, parse_java_uri},
    project_settings::ProjectSettings,
};
use gpui::{App, AppContext as _, AsyncApp, Context, Task, WeakEntity};
use language::point_to_lsp;
use lsp::{
    LanguageServer, NumberOrString, OneOf, Range, SymbolKind,
    request::{self, Request},
};
use serde_json::{Value, json};
use settings::Settings as _;
use std::{
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use text::Rope;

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
        let mut batch = Batch::default();
        let result = if session.scope.epoch.impact.is_some() {
            // Keep confirmed paths even if a later branch exhausts the total budget.
            let timer = cx.background_executor().timer(Duration::from_secs(8));
            let result = smol::future::or(session.query(&query, &mut batch, cx), async {
                timer.await;
                Err("jdt_impact_timeout")
            })
            .await;
            batch.rows.sort_by_key(|row| row.kind != "related_test");
            result
        } else {
            session.query(&query, &mut batch, cx).await
        };
        if let Err(reason) = session.current(cx) {
            return Ok(Batch::unavailable(reason));
        }
        if let Err(reason) = result {
            batch.reasons.insert(reason);
        }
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
    let version = match project.java_semantic_state(scope.tree, None) {
        JavaSemanticState::Ready(version) => version,
        JavaSemanticState::Untracked => return Err("jdt_unavailable"),
        JavaSemanticState::Ambiguous => return Err("jdt_ambiguous"),
        _ => return Err("java_import_not_ready"),
    };
    let id = version.server;
    if !project
        .java_project(scope.tree)
        .and_then(|state| state.snapshot())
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
                if self.scope.epoch.impact.is_some()
                    && !Scope::capture(
                        project,
                        self.scope.files.root_name_str(),
                        self.scope.access,
                        cx,
                    )
                    .is_ok_and(|now| now.epoch == self.scope.epoch)
                {
                    return Err("jdt_changed");
                }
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
        let response = self.server.request::<Wire<R>>(params, self.timeout).await;
        if self.scope.epoch.impact.is_some() && matches!(response, util::ConnectionResult::Timeout)
        {
            return Err("jdt_impact_timeout");
        }
        response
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
        self.check_impact_path(path, cx)?;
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

    async fn query(&self, query: &Query, batch: &mut Batch, cx: &mut AsyncApp) -> Outcome<()> {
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
            *batch = cx
                .background_spawn(async move {
                    let mut batch = Batch::default();
                    symbols(&scope, items, method, name.as_deref(), &mut batch);
                    batch
                })
                .await;
            return Ok(());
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
        let impact = self.scope.epoch.impact.is_some();
        let native = matches!(self.scope.access, Access::Refactoring(_));
        let mut definition = None;
        if impact {
            if enabled(capabilities.definition_provider.as_ref()) {
                let response = self
                    .request::<request::GotoDefinition>(params.clone(), cx)
                    .await;
                let unique = response.as_ref().is_ok_and(|items| items.len() == 1);
                let sites = self.sites(response, batch, cx);
                for site in sites {
                    if unique {
                        let document = self.document(&site.path, cx).await?;
                        if site.identifier(&document).as_deref() != Some(&spelling) {
                            batch.reasons.insert("jdt_definition_mismatch");
                            continue;
                        }
                        definition = Some(site.clone());
                    }
                    if !batch.push(site.fact(
                        &self.scope,
                        "definition",
                        &spelling,
                        request::GotoDefinition::METHOD,
                    )) {
                        return Ok(());
                    }
                }
                if definition.is_none() {
                    batch.reasons.insert("unique_local_definition_unresolved");
                }
            } else {
                batch.reasons.insert("jdt_definition_unsupported");
            }
            batch.reasons.insert("dynamic_usages_unresolved");
        }
        if (impact && !native) || query.operation == Operation::References {
            if enabled(capabilities.references_provider.as_ref()) {
                let mut references = params.clone();
                references["context"] = json!({"includeDeclaration":false});
                let response = self.request::<request::References>(references, cx).await;
                for site in self.sites(response, batch, cx) {
                    let mut fact = site.fact(
                        &self.scope,
                        "reference",
                        &spelling,
                        request::References::METHOD,
                    );
                    fact.related = definition.as_ref().map(Site::location);
                    if !batch.push(fact) {
                        return Ok(());
                    }
                }
            } else {
                batch.reasons.insert("jdt_references_unsupported");
            }
        }
        if (impact && !native) || query.operation == Operation::Implementations {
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
                let sites = self.sites(response, batch, cx);
                if !self
                    .implementations(sites, &spelling, definition.as_ref(), batch, cx)
                    .await
                {
                    return Ok(());
                }
            } else {
                batch.reasons.insert("jdt_implementations_unsupported");
            }
        }
        if definition.is_some()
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
            } else if let Err(reason) = self
                .hierarchy(params, calls, definition.as_ref(), batch, cx)
                .await
            {
                batch.reasons.insert(reason);
            }
        }
        if !native
            && query.operation == Operation::RefactoringImpact
            && let Some(site) = definition
        {
            refactoring_steps(&self.scope, &site, batch);
        }
        Ok(())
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
    fn sites(&self, response: Outcome<Vec<Value>>, batch: &mut Batch, cx: &AsyncApp) -> Vec<Site> {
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
            match Site::parse(&self.scope, &item).and_then(|site| {
                self.check_impact_path(&site.path, cx)?;
                Ok(site)
            }) {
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
        mut params: Value,
        calls: bool,
        definition: Option<&Site>,
        batch: &mut Batch,
        cx: &mut AsyncApp,
    ) -> Outcome<()> {
        if let Some(definition) = definition {
            params = document_params(&definition.path)?;
            params["position"] = json!(definition.range.start);
        }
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
        if let Some(definition) = definition {
            if *definition != root {
                return Err("jdt_call_root_mismatch");
            }
            self.impact_callers(&root, item, batch, cx).await?;
            if matches!(self.scope.access, Access::Refactoring(_)) {
                return Ok(());
            }
        } else {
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
        }
        let params = json!({"item":item});
        for incoming in [true, false] {
            if incoming && definition.is_some() {
                continue;
            }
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
                    .and_then(|site| {
                        self.check_impact_path(&site.path, cx)?;
                        Ok(site)
                    })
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
        FakeLanguageServer, Position,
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

    const CHARGES: &str = "package shop;\npublic class Charges {\n  public static int total(int price) { return price; }\n  public static int total(int price, int tax) { return price + tax; }\n}\n";
    const ORDER: &str = "package shop;\npublic class Order {\n  public int amount() { return true ? Charges.total(1) : amount(); }\n  public int amount(int tax) { return Charges.total(1, tax); }\n}\n";
    const TESTS: &str = "package shop;\nclass OrderTest {\n  @Test void direct() { Charges.total(1); }\n  @Test void indirect() { new Order().amount(); }\n  @Test void other() { new Order().amount(2); }\n}\n";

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
            json!({"spec": {"OrderTest.java": TESTS}, "generated": {"OrderTest.java": TESTS}, "src": {
                "Api.java": "class Api {\n  private void work() {}\n  String lure = \"work\";\n}\n",
                "Charges.java": CHARGES,
                "Order.java": ORDER,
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
                                "org.eclipse.jdt.ls.core.classpathEntries":[
                                    {"kind":3,"path":path!("/app/src")},
                                    {"kind":3,"path":path!("/app/spec"),"attributes":{"test":"true"}},
                                    {"kind":3,"path":path!("/app/generated"),"attributes":{"test":"true","generated":"true"}}
                                ]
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
                &crate::java_project::JavaImportStatus::Ready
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

    fn charge_query() -> Query {
        Query {
            line: Some(2),
            column: Some(20),
            ..Query::new(Operation::SymbolImpact, "app/src/Charges.java".into())
        }
    }

    fn method(file: &str, line: u32, name: &str) -> Value {
        let source = match file {
            "src/Charges.java" => CHARGES,
            "src/Order.java" => ORDER,
            _ => TESTS,
        };
        let row = source.lines().nth(line as usize).expect("fixture line");
        let start = row.find(name).expect("method") as u32;
        let uri =
            lsp::Uri::from_file_path(Path::new(path!("/app")).join(file)).expect("fixture URI");
        json!({"name":format!("{name}()"), "kind":6, "uri":uri,
            "range":span(line,2,row.len() as u32),
            "selectionRange":span(line,start,start+name.len() as u32),
            "data":{"opaque":"not for export"}})
    }

    fn incoming(file: &str, line: u32, caller: &str, callee: &str) -> Value {
        let source = if file == "src/Order.java" {
            ORDER
        } else {
            TESTS
        };
        let row = source.lines().nth(line as usize).expect("fixture line");
        let start = row.rfind(callee).expect("call") as u32;
        json!({"from":method(file,line,caller), "fromRanges":[span(line,start,start+callee.len() as u32)]})
    }

    fn impact_server(server: &FakeLanguageServer, delayed: bool) {
        server.set_request_handler::<Wire<request::GotoDefinition>, _, _>(|_, _| async {
            Ok(Some(vec![
                json!({"uri":uri("Charges.java"),"range":span(2,20,25)}),
            ]))
        });
        server.set_request_handler::<Wire<request::References>, _, _>(|_, _| async { Ok(None) });
        server.set_request_handler::<Wire<request::GotoImplementation>, _, _>(|_, _| async {
            Ok(None)
        });
        server.set_request_handler::<Wire<request::CallHierarchyPrepare>, _, _>(|_, _| async {
            Ok(Some(vec![method("src/Charges.java", 2, "total")]))
        });
        server.set_request_handler::<Wire<request::CallHierarchyOutgoingCalls>, _, _>(
            |_, _| async { Ok(None) },
        );
        server.set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(
            move |params, _| async move {
                let item = &params["item"];
                assert_eq!(item["data"]["opaque"], "not for export");
                if item == &method("src/Charges.java", 2, "total") {
                    let direct = incoming("spec/OrderTest.java", 2, "direct", "total");
                    let mut invalid = incoming("spec/OrderTest.java", 4, "other", "amount");
                    invalid["from"]["selectionRange"] = json!(span(4, 101, 106));
                    return Ok(Some(vec![
                        direct.clone(),
                        direct,
                        incoming("src/Order.java", 2, "amount", "total"),
                        incoming("generated/OrderTest.java", 2, "direct", "total"),
                        incoming("src/.Private.java", 2, "direct", "total"),
                        invalid,
                    ]));
                }
                if delayed {
                    return futures::future::pending().await;
                }
                if item == &method("src/Order.java", 2, "amount") {
                    return Ok(Some(vec![
                        incoming("spec/OrderTest.java", 3, "indirect", "amount"),
                        incoming("src/Order.java", 2, "amount", "amount"),
                    ]));
                }
                assert_ne!(item, &method("src/Order.java", 3, "amount"));
                Ok(None)
            },
        );
    }

    #[gpui::test]
    async fn impact_edit_and_undo_invalidates_pages_proofs_and_relations(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let query = Query {
            limit: Some(1),
            ..charge_query()
        };
        let first = cx
            .update(|cx| session.query(query.clone(), cx))
            .await
            .expect("first page");
        let candidate = first.records.first().expect("direct test");
        assert_eq!(candidate.kind, "related_test");
        let more = Query {
            cursor: Some(first.next_cursor.clone().expect("next page")),
            ..query.clone()
        };
        let second = cx
            .update(|cx| session.query(more.clone(), cx))
            .await
            .expect("second page");
        let proof = session
            .proof(&[first.clone(), second.clone()])
            .expect("current proof");
        assert!(cx.update(|cx| proof.current(cx)));
        let relation = cx
            .update(|cx| session.test_relation(&first, &candidate.id, cx))
            .expect("current test");
        assert!(
            fixture
                .project
                .read_with(cx, |project, cx| relation.is_current(project, cx))
        );
        let ordinary = cx
            .update(|cx| session.query(Query::new(Operation::Project, "app".into()), cx))
            .await
            .expect("project query");
        let queued = cx.update(|cx| {
            let queued = session.query(query.clone(), cx);
            fixture.buffer.update(cx, |buffer, cx| {
                let text = buffer.text();
                buffer.finalize_last_transaction();
                buffer.edit([(0..0, "\n")], None, cx);
                buffer.finalize_last_transaction();
                assert!(buffer.undo(cx).is_some());
                assert_eq!(buffer.text(), text);
                assert!(!buffer.is_dirty());
            });
            queued
        });
        assert!(queued.await.is_err());
        assert!(cx.update(|cx| session.current(&ordinary, cx)));
        assert_ne!(
            fixture.project.read_with(cx, |project, _| project
                .java_source_revision(relation.source.worktree_id)),
            relation.source_revision
        );
        assert!(!cx.update(|cx| session.current(&first, cx)));
        assert!(!cx.update(|cx| session.current(&second, cx)));
        assert!(!cx.update(|cx| proof.current(cx)));
        assert!(
            !fixture
                .project
                .read_with(cx, |project, cx| relation.is_current(project, cx))
        );
        assert!(
            cx.update(|cx| session.test_relation(&first, &candidate.id, cx))
                .is_none()
        );
        assert!(cx.update(|cx| session.query(more, cx)).await.is_err());
        let fresh = cx
            .update(|cx| session.query(query, cx))
            .await
            .expect("fresh impact");
        assert_ne!(first.revision, fresh.revision);
        assert_eq!(
            fresh.records.first().map(|row| &row.id),
            Some(&candidate.id)
        );
        assert!(cx.update(|cx| session.current(&fresh, cx)));
        assert!(!cx.update(|cx| session.current(&first, cx)));
        assert!(!cx.update(|cx| proof.current(cx)));
        let mut relabeled = first.clone();
        relabeled.revision = fresh.revision.clone();
        assert!(!cx.update(|cx| session.current(&relabeled, cx)));
        assert!(session.proof(&[relabeled]).is_none());
        assert!(
            cx.update(|cx| session.test_relation(&fresh, &candidate.id, cx))
                .is_some()
        );
    }

    #[gpui::test]
    async fn impact_old_cursor_cannot_revive_a_replaced_snapshot(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let query = Query {
            limit: Some(1),
            ..charge_query()
        };
        let first = cx
            .update(|cx| session.query(query.clone(), cx))
            .await
            .expect("first analysis");
        let old_cursor = first.next_cursor.clone().expect("next page");
        let (pending, offset) = {
            let history = session.history.lock();
            let (selection, offset) = history.continuation(&old_cursor).expect("active cursor");
            (selection.clone(), offset)
        };
        let delayed = pending.page(offset, 1).expect("page under validation");
        let candidate = first.records.first().expect("direct test");
        assert!(
            cx.update(|cx| session.test_relation(&first, &candidate.id, cx))
                .is_some()
        );
        let latest = cx
            .update(|cx| session.query(query.clone(), cx))
            .await
            .expect("repeat analysis");
        let latest_cursor = latest.next_cursor.clone().expect("new cursor");
        assert_eq!(first.revision, latest.revision);
        assert_ne!(old_cursor, latest_cursor);
        assert!(!cx.update(|cx| session.current(&first, cx)));
        {
            let mut history = session.history.lock();
            assert!(
                !history
                    .pages
                    .iter()
                    .any(|(cursor, _, _)| cursor == &old_cursor)
            );
            assert!(
                history
                    .publish(Some(&old_cursor), pending.clone(), &delayed)
                    .is_err()
            );
            assert!(
                history
                    .publish(Some(&latest_cursor), pending, &delayed)
                    .is_err()
            );
        }
        let next = |cursor: String, cx: &mut TestAppContext| {
            cx.update(|cx| {
                session.query(
                    Query {
                        cursor: Some(cursor),
                        ..query.clone()
                    },
                    cx,
                )
            })
        };
        let replay = next(old_cursor, cx).await;
        let proof = session.proof(std::slice::from_ref(&first));
        let relation = cx.update(|cx| session.test_relation(&first, &candidate.id, cx));
        assert_eq!(
            (
                replay.is_ok(),
                cx.update(|cx| session.current(&first, cx)),
                proof.is_some(),
                relation.is_some(),
                cx.update(|cx| session.current(&latest, cx)),
            ),
            (false, false, false, false, true),
            "old cursor, old page, old proof, old relation, latest page"
        );
        let second = next(latest_cursor.clone(), cx)
            .await
            .expect("valid continuation");
        assert_eq!(second.offset, 1);
        assert!(session.proof(&[latest.clone(), second]).is_some());
        assert!(
            cx.update(|cx| session.test_relation(&latest, &candidate.id, cx))
                .is_some()
        );
        for column in 21..25 {
            let distinct = Query {
                column: Some(column),
                ..query.clone()
            };
            cx.update(|cx| session.query(distinct, cx))
                .await
                .expect("new analysis");
        }
        assert!(!cx.update(|cx| session.current(&latest, cx)));
        assert!(
            !session
                .history
                .lock()
                .pages
                .iter()
                .any(|(cursor, _, _)| cursor == &latest_cursor)
        );
        assert!(next(latest_cursor, cx).await.is_err());
    }

    #[gpui::test]
    async fn impact_rejects_forged_page_and_off_page_candidate(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let mut query = Query {
            limit: Some(1),
            ..charge_query()
        };
        let mut first = cx
            .update(|cx| session.query(query.clone(), cx))
            .await
            .expect("first page");
        let other = ContextSession::new(&fixture.project);
        let identical = cx
            .update(|cx| other.query(query.clone(), cx))
            .await
            .expect("other session");
        assert_eq!(identical.revision, first.revision);
        assert!(!cx.update(|cx| other.current(&first, cx)));
        assert!(other.proof(std::slice::from_ref(&first)).is_none());
        query.cursor = Some(first.next_cursor.clone().expect("next page"));
        let second = cx
            .update(|cx| session.query(query, cx))
            .await
            .expect("second page");
        let candidate = second.records.first().expect("indirect test");
        assert_eq!(candidate.kind, "related_test");
        assert!(
            cx.update(|cx| session.test_relation(&second, &candidate.id, cx))
                .is_some()
        );
        assert!(
            cx.update(|cx| session.test_relation(&first, &candidate.id, cx))
                .is_none()
        );
        let row = first.records.first_mut().expect("direct test");
        let id = row.id.clone();
        row.name = "differentMethod".into();
        assert!(!cx.update(|cx| session.current(&first, cx)));
        assert!(session.proof(std::slice::from_ref(&first)).is_none());
        assert!(
            cx.update(|cx| session.test_relation(&first, &id, cx))
                .is_none()
        );
    }

    fn native_impact(fixture: &Fixture, cx: &mut TestAppContext) -> Task<anyhow::Result<Page>> {
        fixture.project.update(cx, |project, cx| {
            let path = project
                .find_project_path(Path::new(path!("/app/src/Charges.java")), cx)
                .expect("Java source");
            project.java_refactoring_impact(path, Position::new(2, 20), cx)
        })
    }

    #[gpui::test]
    async fn impact_native_preview_keeps_privacy_without_enabling_agent(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let agent_query = Query {
            operation: Operation::RefactoringImpact,
            ..charge_query()
        };
        let before = cx
            .update(|cx| session.query(agent_query.clone(), cx))
            .await
            .expect("agent impact");
        let relation = cx
            .update(|cx| {
                session.test_relation(&before, &before.records.first().expect("candidate").id, cx)
            })
            .expect("relation");
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(true.into())
                });
            })
        });
        assert!(!cx.update(|cx| session.current(&before, cx)));
        assert!(
            !fixture
                .project
                .read_with(cx, |project, cx| relation.is_current(project, cx))
        );
        assert!(
            cx.update(|cx| session.query(agent_query, cx))
                .await
                .is_err()
        );
        let page = native_impact(&fixture, cx)
            .await
            .expect("local native analysis");
        assert_eq!(page.records.len(), 2, "{page:?}");
        assert_eq!(page.total, page.records.len());
        assert!(page.next_cursor.is_none() && !page.complete);
        assert!(page.reasons.contains("java_generated_source_withheld"));
        assert!(page.reasons.contains("jdt_location_withheld"));
        assert!(page.records.iter().all(|row| row.kind == "related_test" && row.site.path == "app/spec/OrderTest.java"));
        assert!(session.proof(&[page]).is_none());
        let (store, trust) = fixture.project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(relation.source.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
        assert!(native_impact(&fixture, cx).await.is_err());
    }

    #[gpui::test]
    async fn impact_native_preview_includes_every_candidate_beyond_agent_page_size(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        let path = Path::new(path!("/app/spec/BatchTest.java"));
        let uri = lsp::Uri::from_file_path(path).expect("test URI");
        let mut source = String::from("package shop;\nclass BatchTest {\n");
        let mut callers = Vec::new();
        for index in 0..55 {
            let name = format!("case{index}");
            let text = format!("  void {name}() {{ Charges.total(1); }}");
            let line = 3 + index * 2;
            let call = text.find("total").expect("invocation") as u32;
            callers.push(json!({
                "from": {
                    "uri":uri, "name":format!("{name}()"), "kind":6,
                    "range":Range::new(Position::new(line - 1, 2), Position::new(line, text.len() as u32)),
                    "selectionRange":span(line, 7, 7 + name.len() as u32)
                },
                "fromRanges":[span(line,call,call + 5)]
            }));
            source.push_str(&format!("  @Test\n{text}\n"));
        }
        source.push_str("}\n");
        fs.insert_file(path, source.into_bytes()).await;
        cx.run_until_parked();
        fixture
            .server
            .set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(
                move |params, _| {
                    let results = (params["item"] == method("src/Charges.java", 2, "total"))
                        .then(|| callers.clone());
                    async move { Ok(results) }
                },
            );
        let native = native_impact(&fixture, cx).await.expect("all candidates");
        assert_eq!(native.total, 55, "{:?}", native.reasons);
        assert!(native.next_cursor.is_none());
        assert_eq!(native.records.len(), 55);
        let first = native.records.first().expect("first candidate");
        assert_eq!(first.name, "case0");
        assert!(first.matches_test_line(3));
        assert!(first.matches_test_line(4));
        assert!(!first.matches_test_line(2));
        assert!(!first.matches_test_line(5));
        let limited = page(&fixture.project, charge_query(), cx).await;
        assert_eq!(limited.records.len(), 20);
        assert!(limited.next_cursor.is_some());
    }

    #[gpui::test]
    async fn impact_run_rechecks_selector_discovery_line_and_original_revision(
        cx: &mut TestAppContext,
    ) {
        use crate::debugger::java::{TestScope, TestSpec, TestState};
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let page = cx
            .update(|cx| session.query(charge_query(), cx))
            .await
            .expect("impact");
        let candidate = page.records.first().expect("direct test");
        let relation = cx
            .update(|cx| session.test_relation(&page, &candidate.id, cx))
            .expect("relation");
        let tree = relation.source.worktree_id;
        let path = Path::new(path!("/app/spec/OrderTest.java"));
        assert!(relation.matches_location(tree, path, 3));
        assert!(!relation.matches_location(tree, path, 4));
        assert!(!relation.matches_location(
            tree,
            Path::new(path!("/app/generated/OrderTest.java")),
            3
        ));
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let lookups = Arc::new(AtomicUsize::new(0));
        let requests = lookups.clone();
        fixture.server.set_request_handler::<request::ExecuteCommand, _, _>(move |params, _| {
            let requests = requests.clone();
            async move {
                let test = lsp::Uri::from_file_path(path!("/app/spec/OrderTest.java")).expect("test URI");
                let result = match params.command.as_str() {
                    "vscode.java.resolveMainClass" => json!([]),
                    "vscode.java.test.findJavaProjects" => json!([{
                        "projectName":"app", "fullName":"app", "testLevel":3, "testKind":0,
                        "uri":lsp::Uri::from_file_path(path!("/app")).expect("app URI"), "jdtHandler":"=app"
                    }]),
                    "vscode.java.test.findTestPackagesAndTypes" | "vscode.java.test.findTestTypesAndMethods" => json!([{
                        "projectName":"app", "fullName":"shop.OrderTest", "testLevel":5, "testKind":0,
                        "uri":test, "range":span(1,6,15), "children":[{
                            "projectName":"app", "fullName":"shop.OrderTest#direct", "testLevel":6, "testKind":0,
                            "uri":test, "range":span(3,13,19)
                        }]
                    }]),
                    "java.project.getClasspaths" => {
                        requests.fetch_add(1, Ordering::SeqCst);
                        anyhow::bail!("ordinary debug reached classpath lookup")
                    }
                    other => panic!("unexpected launch command {other}"),
                };
                Ok(Some(result))
            }
        });
        let catalog = fixture
            .project
            .update(cx, |project, cx| {
                project.lsp_store().update(cx, |store, _| {
                    store.java_debug_tools_initialized(relation.version.server)
                });
                project.java_catalog(tree, cx)
            })
            .await
            .expect("catalog");
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        let run = |name: &str, cx: &mut TestAppContext| {
            let spec = TestSpec {
                scope: TestScope::Method,
                names: vec![format!("shop.OrderTest#{name}")],
                integration: false,
            };
            cx.update(|cx| {
                catalog.run_with_relation(
                    "app".into(),
                    spec,
                    name.into(),
                    Some(relation.clone()),
                    cx,
                )
            })
        };
        let wrong_selection = run("indirect", cx).await.expect_err("different selector");
        assert!(
            wrong_selection
                .to_string()
                .contains("related test has changed")
        );
        let wrong_line = run("direct", cx).await.expect_err("wrong declaration");
        assert!(
            wrong_line.to_string().contains("did not discover"),
            "{wrong_line}"
        );
        let debug = |method: &str, reviewed: bool, cx: &mut TestAppContext| {
            let project = fixture.project.clone();
            let relation = reviewed.then(|| relation.clone());
            let mut binary = dap::adapters::DebugAdapterBinary {
                command: None,
                arguments: Vec::new(),
                envs: Default::default(),
                cwd: None,
                connection: None,
                request_args: dap::StartDebuggingRequestArguments {
                    request: dap::StartDebuggingRequestArgumentsRequest::Launch,
                    configuration: json!({
                        "request":"launch", "projectName":"app",
                        "test":{"scope":"method","names":[format!("shop.OrderTest#{method}")]}
                    }),
                },
            };
            cx.update(|cx| {
                cx.spawn(async move |cx| {
                    crate::debugger::java::prepare(
                        project,
                        tree,
                        "OrderTest".into(),
                        &mut binary,
                        relation,
                        cx,
                    )
                    .await
                    .map(drop)
                })
            })
        };
        let mismatch = debug("indirect", true, cx)
            .await
            .expect_err("another method");
        assert!(
            mismatch.to_string().contains("related test has changed"),
            "{mismatch}"
        );
        let mismatch = debug("direct", true, cx)
            .await
            .expect_err("wrong debug declaration");
        assert!(
            mismatch.to_string().contains("did not discover"),
            "{mismatch}"
        );
        drop(debug("direct", true, cx));
        assert_eq!(lookups.load(Ordering::SeqCst), 0);
        let plain = debug("direct", false, cx)
            .await
            .expect_err("unreviewed control");
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
        assert_eq!(
            plain.to_string(),
            i18n::t("Could not resolve the Java classpath. Refresh the project import.")
        );
        let (store, worktree) = fixture.project.read_with(cx, |project, cx| {
            (
                project.dap_store(),
                project.worktree_for_id(tree, cx).expect("worktree"),
            )
        });
        let foreign = store.update(cx, |store, cx| {
            store.new_session(
                None,
                dap::FakeAdapter::ADAPTER_NAME.into(),
                Default::default(),
                None,
                Default::default(),
                cx,
            )
        });
        let boot = |cx: &mut TestAppContext| {
            store.update(cx, |store, cx| {
                store.boot_session_with_review(
                    foreign.clone(),
                    dap::adapters::DebugTaskDefinition {
                        adapter: dap::JAVA_JDT.into(),
                        label: "OrderTest".into(),
                        config: json!({"request":"launch", "projectName":"app",
                            "test":{"scope":"method","names":["shop.OrderTest#direct"]}}),
                        tcp_connection: None,
                    },
                    worktree.clone(),
                    Some(relation.clone()),
                    |_| true,
                    cx,
                )
            })
        };
        let mismatch = boot(cx).await.expect_err("another session adapter");
        assert!(
            mismatch.to_string().contains("related test has changed"),
            "{mismatch}"
        );
        foreign.update(cx, |session, cx| session.shutdown(cx)).await;
        let stopped = boot(cx).await.expect_err("stopped session");
        assert!(
            stopped.to_string().contains("Debug session stopped"),
            "{stopped}"
        );
        fixture.buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "\n")], None, cx);
            assert!(buffer.undo(cx).is_some());
        });
        let stale = run("direct", cx).await.expect_err("stale relation");
        assert!(stale.to_string().contains("related test has changed"));
        let stale = debug("direct", true, cx)
            .await
            .expect_err("stale debug relation");
        assert!(
            stale.to_string().contains("related test has changed"),
            "{stale}"
        );
        assert!(fixture.project.read_with(cx, |project, _| matches!(
            project.java_tests(),
            TestState::Idle
        )));
    }

    #[gpui::test]
    async fn impact_trust_round_trip_invalidates_discovery_evidence(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let page = cx
            .update(|cx| session.query(charge_query(), cx))
            .await
            .expect("impact");
        let proof = session.proof(std::slice::from_ref(&page)).expect("proof");
        let record = page.records.first().expect("candidate");
        let relation = cx
            .update(|cx| session.test_relation(&page, &record.id, cx))
            .expect("relation");
        let (store, trust) = fixture.project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        let tree = relation.source.worktree_id;
        let pending = native_impact(&fixture, cx);
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
            trust.trust(
                &store,
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            );
        });
        assert!(!cx.update(|cx| session.current(&page, cx)));
        assert!(!cx.update(|cx| proof.current(cx)));
        assert!(
            !fixture
                .project
                .read_with(cx, |project, cx| relation.is_current(project, cx))
        );
        assert!(pending.await.is_err());
    }

    #[gpui::test]
    async fn impact_maven_requires_the_original_inputs_after_preparing_the_launcher(
        cx: &mut TestAppContext,
    ) {
        use crate::maven::test_run::validate_related_launch;
        use fs::Fs as _;
        let fixture = fixture(cx).await;
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        let git = Path::new(path!("/app/.git"));
        fs.create_dir(git).await.expect("repository");
        fs.insert_file(git.join("HEAD"), b"ref: refs/heads/main\n".to_vec())
            .await;
        fs.set_branch_name(git, Some("main"));
        fs.set_head_for_repo(git, &[], "first");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        fixture
            .project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let page = cx
            .update(|cx| session.query(charge_query(), cx))
            .await
            .expect("impact");
        let row = page.records.first().expect("candidate");
        let relation = cx
            .update(|cx| session.test_relation(&page, &row.id, cx))
            .expect("relation");
        let validate = |active, cx: &mut TestAppContext| {
            let (send, receive) = async_channel::bounded(1);
            cx.update(|cx| {
                validate_related_launch(
                    fixture.project.downgrade(),
                    relation.clone(),
                    send,
                    move |_| active,
                    cx,
                )
            });
            receive
        };
        validate(true, cx)
            .recv()
            .await
            .expect("permit")
            .expect("unchanged inputs");
        assert!(
            validate(false, cx).recv().await.expect("reply").is_err(),
            "cancelled job"
        );

        fs.pause_events();
        fs.insert_file(git.join("HEAD"), b"ref: refs/heads/feature\n".to_vec())
            .await;
        assert!(
            fixture
                .project
                .read_with(cx, |project, cx| relation.is_current(project, cx))
        );
        assert!(
            validate(true, cx).recv().await.expect("reply").is_err(),
            "the branch changed while Maven loaded the environment"
        );
        fs.unpause_events_and_flush();
    }

    #[gpui::test]
    async fn impact_maven_launch_permit_does_not_survive_an_edit_and_undo(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let session = ContextSession::new(&fixture.project);
        let page = cx
            .update(|cx| session.query(charge_query(), cx))
            .await
            .expect("impact");
        let row = page.records.first().expect("candidate");
        let relation = cx
            .update(|cx| session.test_relation(&page, &row.id, cx))
            .expect("relation");
        fixture.buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "\n")], None, cx);
            assert!(buffer.undo(cx).is_some());
        });
        cx.run_until_parked();
        let (send, receive) = async_channel::bounded(1);
        cx.update(|cx| {
            crate::maven::test_run::validate_related_launch(
                fixture.project.downgrade(),
                relation,
                send,
                |_| true,
                cx,
            )
        });
        assert!(receive.recv().await.expect("reply").is_err());
    }

    #[gpui::test]
    async fn impact_branch_round_trip_invalidates_proof_and_relation(cx: &mut TestAppContext) {
        use fs::Fs as _;
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let fs = fixture
            .project
            .read_with(cx, |project, _| project.fs().as_fake());
        let git = Path::new(path!("/app/.git"));
        fs.create_dir(git).await.expect("local repository");
        let mut original: Option<(
            Page,
            crate::java_context::Proof,
            crate::java_context::TestRelation,
        )> = None;
        let session = ContextSession::new(&fixture.project);
        for branch in ["main", "feature", "main"] {
            fs.set_branch_name(git, Some(branch));
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(1));
            fixture
                .project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            cx.run_until_parked();
            fixture.project.read_with(cx, |project, cx| {
                let repository = project
                    .repositories(cx)
                    .values()
                    .next()
                    .expect("repository")
                    .read(cx);
                assert_eq!(
                    repository.branch.as_ref().map(|current| current.name()),
                    Some(branch)
                );
            });
            let current = cx
                .update(|cx| session.query(charge_query(), cx))
                .await
                .expect("impact");
            if let Some((page, proof, relation)) = &original {
                assert_ne!(current.revision, page.revision);
                let delta = Query {
                    since: Some(page.revision.clone()),
                    ..charge_query()
                };
                assert!(cx.update(|cx| session.query(delta, cx)).await.is_err());
                assert!(!cx.update(|cx| session.current(page, cx)));
                assert!(!cx.update(|cx| proof.current(cx)));
                assert!(
                    !fixture
                        .project
                        .read_with(cx, |project, cx| relation.is_current(project, cx))
                );
            } else {
                let proof = session
                    .proof(std::slice::from_ref(&current))
                    .expect("proof");
                let row = current.records.first().expect("candidate");
                let relation = cx
                    .update(|cx| session.test_relation(&current, &row.id, cx))
                    .expect("relation");
                original = Some((current, proof, relation));
            }
        }
    }

    #[gpui::test]
    async fn impact_tracks_direct_and_indirect_test_declarations_without_other_overloads(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        let result = page(&fixture.project, charge_query(), cx).await;
        let candidates = result
            .records
            .iter()
            .filter(|row| row.kind == "related_test")
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 2, "{result:?}");
        for (row, (name, depth, line)) in candidates
            .iter()
            .zip([("direct", "1", 2), ("indirect", "2", 3)])
        {
            assert_eq!(row.name, name);
            assert_eq!(row.site.path, "app/spec/OrderTest.java");
            assert_eq!(row.site.module.as_deref(), Some("app"));
            assert_eq!(row.site.range.map(|range| range.start.line), Some(line));
            assert_eq!(
                row.related.as_ref().and_then(|site| site.range),
                Some(span(2, 20, 25))
            );
            assert_eq!(row.confidence, "candidate");
            assert_eq!(row.detail["class"], "shop.OrderTest");
            assert_eq!(row.detail["scope"], "test");
            assert_eq!(row.detail["depth"], depth);
            assert!(row.detail["call_path"].contains("total"));
            assert_eq!(row.detail["call_path"].contains("amount"), depth == "2");
        }
        assert!(!result.complete);
        for reason in [
            "dynamic_usages_unresolved",
            "jdt_call_cycle",
            "jdt_location_withheld",
            "java_generated_source_withheld",
            "jdt_invalid_range",
        ] {
            assert!(result.reasons.contains(reason), "{result:?}");
        }
        let payload = serde_json::to_string(&result).expect("payload");
        for forbidden in [".Private", "generated/OrderTest.java", "not for export"] {
            assert!(!payload.contains(forbidden));
        }
        fixture
            .server
            .set_request_handler::<Wire<request::CallHierarchyPrepare>, _, _>(|_, _| async {
                Ok(Some(vec![method("src/Charges.java", 3, "total")]))
            });
        let mismatch = page(&fixture.project, charge_query(), cx).await;
        assert!(mismatch.reasons.contains("jdt_call_root_mismatch"));
        assert!(
            !mismatch
                .records
                .iter()
                .any(|row| row.kind == "related_test")
        );
    }

    #[gpui::test]
    async fn impact_jdt_call_site_selections_resolve_to_the_enclosing_declaration(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        fixture
            .server
            .set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(
                |params, _| async move {
                    let item = &params["item"];
                    let mut call = if item["uri"] == json!(uri("Charges.java")) {
                        incoming("src/Order.java", 2, "amount", "total")
                    } else if item["uri"] == json!(uri("Order.java")) {
                        assert_eq!(item["selectionRange"], json!(span(2, 46, 51)));
                        incoming("spec/OrderTest.java", 3, "indirect", "amount")
                    } else {
                        return Ok(None);
                    };
                    call["from"]["selectionRange"] = call["fromRanges"][0].clone();
                    Ok(Some(vec![call]))
                },
            );
        let result = page(
            &fixture.project,
            Query {
                line: Some(2),
                column: Some(46),
                ..Query::new(Operation::SymbolImpact, "app/src/Order.java".into())
            },
            cx,
        )
        .await;
        let method = result
            .records
            .iter()
            .find(|row| row.kind == "related_test")
            .expect("indirect test");
        assert_eq!(method.name, "indirect");
        assert_eq!(method.site.range, Some(span(3, 13, 21)));
        assert_eq!(
            method.detail["call_path"],
            "OrderTest.indirect → Order.amount → Charges.total"
        );
    }

    #[gpui::test]
    async fn impact_timeout_keeps_verified_paths(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, true);
        let session = ContextSession::new(&fixture.project);
        let pending = cx.update(|cx| session.query(charge_query(), cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(30));
        let partial = pending.await.expect("bounded query");
        assert!(partial.reasons.contains("jdt_impact_timeout"));
        assert!(
            partial
                .records
                .iter()
                .any(|row| row.kind == "related_test" && row.name == "direct")
        );
    }

    #[gpui::test]
    async fn impact_rejects_forged_members_and_generated_references_per_branch(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        fixture
            .server
            .set_request_handler::<Wire<request::References>, _, _>(|_, _| async {
                let generated = method("generated/OrderTest.java", 2, "direct");
                Ok(Some(vec![
                    json!({"uri":generated["uri"],"range":span(2,32,37)}),
                ]))
            });
        fixture
            .server
            .set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(
                |params, _| async move {
                    if params["item"] != method("src/Charges.java", 2, "total") {
                        return Ok(None);
                    }
                    let direct = incoming("spec/OrderTest.java", 2, "direct", "total");
                    let mut invalid = direct.clone();
                    invalid["from"]["name"] = json!("spoofed method title");
                    let mut fake = direct.clone();
                    fake["from"]["name"] = json!("wrongMethod()");
                    let mut outside = direct.clone();
                    outside["from"]["uri"] = json!("file:///outside/OrderTest.java");
                    Ok(Some(vec![invalid, fake, outside, direct]))
                },
            );
        let result = page(&fixture.project, charge_query(), cx).await;
        assert!(
            result
                .records
                .iter()
                .any(|row| row.kind == "related_test" && row.name == "direct")
        );
        assert!(!result.records.iter().any(|row| row.name == "wrongMethod" || row.site.path.starts_with("app/generated/")));
        for reason in [
            "jdt_symbol_label_withheld",
            "jdt_method_mismatch",
            "jdt_nonlocal_or_invalid_uri",
            "java_generated_source_withheld",
        ] {
            assert!(result.reasons.contains(reason), "{result:?}");
        }
    }

    #[gpui::test]
    async fn impact_bounds_duplicate_call_sites_and_keeps_one_candidate(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, false);
        fixture
            .server
            .set_request_handler::<Wire<request::CallHierarchyIncomingCalls>, _, _>(|_, _| async {
                Ok(Some(vec![
                    incoming(
                        "spec/OrderTest.java",
                        2,
                        "direct",
                        "total"
                    );
                    513
                ]))
            });
        let result = page(&fixture.project, charge_query(), cx).await;
        assert!(result.reasons.contains("jdt_impact_call_limit"));
        assert_eq!(
            result
                .records
                .iter()
                .filter(|row| row.kind == "related_test")
                .count(),
            1
        );
    }

    #[gpui::test]
    async fn impact_revocation_discards_an_inflight_partial_result(cx: &mut TestAppContext) {
        let fixture = fixture(cx).await;
        impact_server(&fixture.server, true);
        let session = ContextSession::new(&fixture.project);
        let pending = cx.update(|cx| session.query(charge_query(), cx));
        cx.run_until_parked();
        let (store, tree, trusted) = fixture.project.read_with(cx, |project, cx| {
            (
                project.worktree_store().downgrade(),
                project.worktrees(cx).next().expect("tree").read(cx).id(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        trusted.update(cx, |trust, cx| {
            trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx)
        });
        cx.executor().advance_clock(Duration::from_secs(30));
        assert!(pending.await.is_err());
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
            if params["item"]["uri"] == json!(uri("Client.java")) {
                assert_eq!(params["item"]["selectionRange"], json!(span(1,19,23)));
                return Ok(None);
            }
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
