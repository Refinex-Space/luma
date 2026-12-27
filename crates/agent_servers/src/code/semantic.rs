mod edit;
mod index;

#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use gpui::{App, AsyncApp, Entity, EntityId, Task};
use language::{Buffer, DiskState};
use lsp::{
    OneOf,
    request::{self, Request as _},
};
use project::{
    Project, ProjectPath, java_project::JavaImportStatus, project_settings::ProjectSettings,
    trusted_worktrees::TrustedWorktrees,
};
use serde_json::{Value, json};
use settings::Settings as _;
use text::{Bias, ToOffset as _};

use super::{blocked, check_path, sensitive};

const MAX_RESULTS: usize = 32;

type TextEdits = Vec<(Range<usize>, String)>;

#[derive(Default)]
pub(super) struct Semantic {
    pub proof: Option<Proof>,
    pub data: Value,
    pub locations: Vec<(Entity<Buffer>, Range<usize>)>,
    pub edits: Vec<(Entity<Buffer>, clock::Global, TextEdits)>,
}

#[derive(Clone)]
pub(super) struct Proof {
    server: Arc<lsp::LanguageServer>,
    version: i32,
    java_revision: Option<(u64, u64)>,
}

impl Proof {
    pub(super) fn verify(
        &self,
        project: &Project,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Result<()> {
        let store = project.lsp_store().read(cx);
        let id = self.server.server_id();
        ensure!(
            self.server.is_connected()
                && store
                    .language_server_for_id(id)
                    .is_some_and(|server| Arc::ptr_eq(&server, &self.server))
                && store
                    .relevant_server_ids_for_capability_check(buffer, cx)
                    .contains(&id)
                && store.is_current_document_version(buffer.read(cx), id, self.version),
            "stale"
        );
        if let Some(expected) = self.java_revision {
            let path =
                ProjectPath::from_file(buffer.read(cx).file().context("stale")?.as_ref(), cx);
            let mut imports = project.java_projects_for_worktree(path.worktree_id);
            let (actual, state) = imports.next().context("stale")?;
            ensure!(
                imports.next().is_none()
                    && actual == id
                    && state.status() == &JavaImportStatus::Ready
                    && (
                        state.snapshot().context("stale")?.revision,
                        state.generated_revision()
                    ) == expected,
                "stale"
            );
        }
        Ok(())
    }
}

pub(super) fn query(
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    range: Range<usize>,
    action: &str,
    value: Option<&str>,
    cx: &mut App,
) -> Task<Result<Semantic>> {
    let write = matches!(action, "apply_action" | "rename" | "format");
    let selection = Selection::capture(project, buffer, range, write, cx);
    let action = action.to_owned();
    let value = value.map(str::to_owned);
    cx.spawn(async move |cx| {
        let selection = selection?;
        selection.check(cx)?;
        let result = match action.as_str() {
            "java" | "spring" => selection.index(&action, value.as_deref(), cx).await?,
            "diagnostics" | "quality" => selection.diagnostics(action == "quality", cx)?,
            _ => {
                let service = selection.service(&action, cx)?;
                let mut result = match action.as_str() {
                    "definition" | "references" | "implementations" | "callers" | "callees" => {
                        service.navigate(&action, cx).await?
                    }
                    "signature" => service.signature(cx).await?,
                    "actions" => service.actions(None, cx).await?,
                    "apply_action" => {
                        service
                            .actions(Some(value.as_deref().context("invalid_arguments")?), cx)
                            .await?
                    }
                    "rename" => {
                        service
                            .rename(value.context("invalid_arguments")?, cx)
                            .await?
                    }
                    "format" => service.format(cx).await?,
                    _ => bail!("unsupported"),
                };
                service.check(cx)?;
                result.proof = Some(Proof {
                    server: service.server.clone(),
                    version: service.version,
                    java_revision: service.java_revision,
                });
                result
            }
        };
        selection.check(cx)?;
        Ok(result)
    })
}

// The server can answer with any number of targets, including unversioned edits to
// closed files. Pin file metadata and open buffer clocks before issuing the request.
struct Selection {
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    path: ProjectPath,
    files: worktree::Snapshot,
    opened: BTreeMap<ProjectPath, (EntityId, clock::Global, DiskState)>,
    document: lsp::TextDocumentIdentifier,
    range: lsp::Range,
    write: bool,
}

impl Selection {
    fn capture(
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        range: Range<usize>,
        write: bool,
        cx: &App,
    ) -> Result<Self> {
        let owner = project.read(cx);
        ensure!(owner.is_local() && !owner.is_shared(), "restricted");
        let source = buffer.read(cx);
        let path = ProjectPath::from_file(source.file().context("stale")?.as_ref(), cx);
        check_path(owner, &path, write, cx)?;
        ensure!(
            range.start <= range.end
                && range.end <= source.len()
                && source.clip_offset(range.start, Bias::Left) == range.start
                && source.clip_offset(range.end, Bias::Right) == range.end,
            "stale"
        );
        let files = owner
            .worktree_for_id(path.worktree_id, cx)
            .context("stale")?
            .read(cx)
            .snapshot();
        let opened = owner
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|handle| {
                let document = handle.read(cx);
                let file = document.file()?;
                let path = ProjectPath::from_file(file.as_ref(), cx);
                (path.worktree_id == files.id()).then(|| {
                    (
                        path,
                        (handle.entity_id(), document.version(), file.disk_state()),
                    )
                })
            })
            .collect();
        let uri = lsp::Uri::from_file_path(files.absolutize(&path.path))
            .map_err(|_| anyhow!("restricted"))?;
        let range = lsp::Range::new(
            language::point_to_lsp(source.offset_to_point_utf16(range.start)),
            language::point_to_lsp(source.offset_to_point_utf16(range.end)),
        );
        Ok(Self {
            project,
            buffer,
            path,
            files,
            opened,
            document: lsp::TextDocumentIdentifier::new(uri),
            range,
            write,
        })
    }

    fn check_path(&self, path: &ProjectPath, write: bool, cx: &App) -> Result<()> {
        let project = self.project.read(cx);
        ensure!(
            path.worktree_id == self.path.worktree_id
                && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
            "restricted"
        );
        check_path(project, path, write, cx)?;
        let tree = project
            .worktree_for_id(path.worktree_id, cx)
            .context("stale")?;
        let tree = tree.read(cx);
        let previous = self
            .files
            .entry_for_path(&path.path)
            .context("restricted")?;
        ensure!(
            tree.abs_path() == *self.files.abs_path()
                && tree.entry_for_path(&path.path) == Some(previous),
            "stale"
        );
        Ok(())
    }

    fn validate(
        &self,
        path: &ProjectPath,
        handle: &Entity<Buffer>,
        write: bool,
        cx: &App,
    ) -> Result<()> {
        self.check_path(path, write, cx)?;
        let buffer = handle.read(cx);
        let file = buffer.file().context("stale")?;
        let disk = file.disk_state();
        let entry = self.files.entry_for_path(&path.path).context("stale")?;
        ensure!(
            !buffer.has_conflict()
                && !file.is_private()
                && disk.exists()
                && disk.mtime() == entry.mtime
                && ProjectPath::from_file(file.as_ref(), cx) == *path
                && self.project.read(cx).get_open_buffer(path, cx).as_ref() == Some(handle),
            "stale"
        );
        ensure!(
            !write || (buffer.capability().editable() && !self.project.read(cx).is_read_only(cx)),
            "restricted"
        );
        match self.opened.get(path) {
            Some((id, clock, state)) => ensure!(
                *id == handle.entity_id() && *clock == buffer.version() && *state == disk,
                "stale"
            ),
            None => ensure!(!buffer.is_dirty() && path != &self.path, "stale"),
        }
        Ok(())
    }

    fn check(&self, cx: &AsyncApp) -> Result<()> {
        self.buffer.read_with(cx, |_, cx| {
            self.validate(&self.path, &self.buffer, self.write, cx)
        })
    }

    fn target(&self, uri: &lsp::Uri, write: bool, cx: &App) -> Result<ProjectPath> {
        ensure!(
            uri.scheme() == "file"
                && uri.host().is_none()
                && uri.query().is_none()
                && uri.fragment().is_none(),
            "restricted"
        );
        let absolute = uri.to_file_path().map_err(|_| anyhow!("restricted"))?;
        let project = self.project.read(cx);
        let path = project
            .find_project_path(&absolute, cx)
            .context("restricted")?;
        ensure!(self.files.absolutize(&path.path) == absolute, "restricted");
        self.check_path(&path, write, cx)?;
        Ok(path)
    }

    async fn open(
        &self,
        path: &ProjectPath,
        write: bool,
        cx: &mut AsyncApp,
    ) -> Result<Entity<Buffer>> {
        self.check(cx)?;
        self.project
            .read_with(cx, |_, cx| self.check_path(path, write, cx))?;
        let buffer = self
            .project
            .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
            .await
            .map_err(|_| anyhow!("failed"))?;
        self.project
            .read_with(cx, |_, cx| self.validate(path, &buffer, write, cx))?;
        Ok(buffer)
    }

    fn supports(&self, id: lsp::LanguageServerId, method: &str, cx: &App) -> bool {
        let registration = match method {
            request::CallHierarchyIncomingCalls::METHOD
            | request::CallHierarchyOutgoingCalls::METHOD => request::CallHierarchyPrepare::METHOD,
            request::CodeActionResolveRequest::METHOD => request::CodeActionRequest::METHOD,
            _ => method,
        };
        let supports = |capabilities: &lsp::ServerCapabilities| match method {
            request::GotoDefinition::METHOD => !matches!(
                capabilities.definition_provider,
                None | Some(OneOf::Left(false))
            ),
            request::References::METHOD => !matches!(
                capabilities.references_provider,
                None | Some(OneOf::Left(false))
            ),
            request::GotoImplementation::METHOD => !matches!(
                capabilities.implementation_provider,
                None | Some(lsp::ImplementationProviderCapability::Simple(false))
            ),
            request::SignatureHelpRequest::METHOD => capabilities.signature_help_provider.is_some(),
            request::HoverRequest::METHOD => !matches!(
                capabilities.hover_provider,
                None | Some(lsp::HoverProviderCapability::Simple(false))
            ),
            request::CallHierarchyPrepare::METHOD
            | request::CallHierarchyIncomingCalls::METHOD
            | request::CallHierarchyOutgoingCalls::METHOD => !matches!(
                capabilities.call_hierarchy_provider,
                None | Some(lsp::CallHierarchyServerCapability::Simple(false))
            ),
            request::CodeActionRequest::METHOD => !matches!(
                capabilities.code_action_provider,
                None | Some(lsp::CodeActionProviderCapability::Simple(false))
            ),
            request::CodeActionResolveRequest::METHOD => matches!(
                    &capabilities.code_action_provider,
                    Some(lsp::CodeActionProviderCapability::Options(options)) if options.resolve_provider == Some(true)),
            request::Rename::METHOD => !matches!(
                capabilities.rename_provider,
                None | Some(OneOf::Left(false))
            ),
            request::RangeFormatting::METHOD => !matches!(
                capabilities.document_range_formatting_provider,
                None | Some(OneOf::Left(false))
            ),
            request::Formatting::METHOD => !matches!(
                capabilities.document_formatting_provider,
                None | Some(OneOf::Left(false))
            ),
            _ => false,
        };
        self.project
            .read(cx)
            .lsp_store()
            .read(cx)
            .opened_buffer_supports(self.buffer.read(cx), id, registration, supports, cx)
    }

    fn java_revision(
        &self,
        project: &Project,
        server: &lsp::LanguageServer,
    ) -> Result<Option<(u64, u64)>> {
        if server.name().0.as_ref() != "jdtls" {
            return Ok(None);
        }
        let mut imports = project.java_projects_for_worktree(self.path.worktree_id);
        let (id, state) = imports.next().context("not_ready")?;
        ensure!(
            imports.next().is_none() && id == server.server_id(),
            "ambiguous"
        );
        ensure!(state.status() == &JavaImportStatus::Ready, "not_ready");
        let model = state.snapshot().context("not_ready")?;
        ensure!(model.root == *self.files.abs_path(), "restricted");
        Ok(Some((model.revision, state.generated_revision())))
    }

    fn service(&self, action: &str, cx: &AsyncApp) -> Result<Service<'_>> {
        self.project.read_with(cx, |project, cx| {
            let store = project.lsp_store();
            let store = store.read(cx);
            let buffer = self.buffer.read(cx);
            let mut servers = store
                .relevant_server_ids_for_capability_check(&self.buffer, cx)
                .into_iter()
                .filter_map(|id| {
                    let server = store.language_server_for_id(id)?;
                    let version = store.current_document_version(buffer, id)?;
                    server.is_connected().then_some((server, version))
                })
                .collect::<Vec<_>>();
            ensure!(!servers.is_empty(), "not_ready");
            if self.path.path.extension() == Some("java") {
                servers.retain(|(server, _)| server.name().0.as_ref() == "jdtls");
                let (server, _) = servers.first().context("not_ready")?;
                self.java_revision(project, server)?;
            }
            servers.sort_by_key(|(server, _)| server.server_id());
            let (server, version) = servers
                .into_iter()
                .find(|(server, _)| {
                    let capabilities = server.capabilities();
                    if capabilities
                        .position_encoding
                        .is_some_and(|value| value != lsp::PositionEncodingKind::UTF16)
                    {
                        return false;
                    }
                    let method = match action {
                        "definition" => request::GotoDefinition::METHOD,
                        "references" => request::References::METHOD,
                        "implementations" => request::GotoImplementation::METHOD,
                        "signature" => {
                            return self.supports(
                                server.server_id(),
                                request::SignatureHelpRequest::METHOD,
                                cx,
                            ) || self.supports(
                                server.server_id(),
                                request::HoverRequest::METHOD,
                                cx,
                            );
                        }
                        "callers" | "callees" => request::CallHierarchyPrepare::METHOD,
                        "actions" | "apply_action" => request::CodeActionRequest::METHOD,
                        "rename" => request::Rename::METHOD,
                        "format" if self.range.start != self.range.end => {
                            request::RangeFormatting::METHOD
                        }
                        "format" => request::Formatting::METHOD,
                        _ => return false,
                    };
                    self.supports(server.server_id(), method, cx)
                })
                .context("unsupported")?;
            let timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            Ok(Service {
                selection: self,
                java_revision: self.java_revision(project, &server)?,
                server,
                version,
                timeout,
            })
        })
    }

    async fn locations(&self, items: Vec<lsp::Location>, cx: &mut AsyncApp) -> Result<Semantic> {
        ensure!(items.len() <= 10_000, "too_large");
        let mut restricted = false;
        let mut targets = Vec::new();
        let mut truncated = false;
        for item in items {
            let path = match self
                .project
                .read_with(cx, |_, cx| self.target(&item.uri, false, cx))
            {
                Ok(path) => path,
                Err(error) if error.to_string() == "restricted" => {
                    restricted = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if targets
                .iter()
                .any(|(other, range, _)| *other == path && *range == item.range)
            {
                continue;
            }
            let buffer = self.open(&path, false, cx).await?;
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let range = byte_range(&snapshot, item.range)?;
            if sensitive_context(&snapshot, &range) {
                restricted = true;
                continue;
            }
            if targets.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
            targets.push((
                path,
                item.range,
                (buffer, range, snapshot.version().clone()),
            ));
        }
        let mut result = Semantic::default();
        self.project.read_with(cx, |_, cx| -> Result<()> {
            for (path, _, (buffer, range, version)) in targets {
                self.validate(&path, &buffer, false, cx)?;
                ensure!(buffer.read(cx).version() == version, "stale");
                result.locations.push((buffer, range));
            }
            Ok(())
        })?;
        let status = match (result.locations.is_empty(), restricted) {
            (true, true) => "restricted",
            (true, false) => "no_match",
            (false, true) => "partial",
            (false, false) => "ok",
        };
        result.data = json!({"status":status,"truncated":truncated});
        Ok(result)
    }
}

struct Service<'a> {
    selection: &'a Selection,
    server: Arc<lsp::LanguageServer>,
    java_revision: Option<(u64, u64)>,
    version: i32,
    timeout: Duration,
}

impl Service<'_> {
    fn supports(&self, method: &str, cx: &AsyncApp) -> bool {
        self.selection.project.read_with(cx, |_, cx| {
            self.selection.supports(self.server.server_id(), method, cx)
        })
    }

    fn check(&self, cx: &AsyncApp) -> Result<()> {
        self.selection.check(cx)?;
        self.selection.project.read_with(cx, |project, cx| {
            let store = project.lsp_store();
            let store = store.read(cx);
            let id = self.server.server_id();
            let buffer = &self.selection.buffer;
            ensure!(
                self.selection.java_revision(project, &self.server)? == self.java_revision,
                "stale"
            );
            ensure!(
                self.server.is_connected()
                    && store
                        .language_server_for_id(id)
                        .is_some_and(|server| Arc::ptr_eq(&server, &self.server))
                    && store
                        .relevant_server_ids_for_capability_check(buffer, cx)
                        .contains(&id)
                    && store.is_current_document_version(buffer.read(cx), id, self.version),
                "stale"
            );
            Ok(())
        })
    }

    fn position(&self) -> lsp::TextDocumentPositionParams {
        lsp::TextDocumentPositionParams {
            text_document: self.selection.document.clone(),
            position: self.selection.range.start,
        }
    }

    async fn request<R: request::Request + 'static>(
        &self,
        params: R::Params,
        cx: &AsyncApp,
    ) -> Result<R::Result>
    where
        R::Result: Send + 'static,
    {
        self.check(cx)?;
        ensure!(self.supports(R::METHOD, cx), "unsupported");
        let _guard = self
            .selection
            .project
            .read_with(cx, |project, cx| {
                project
                    .lsp_store()
                    .read(cx)
                    .prevent_workspace_edits(self.server.server_id())
            })
            .context("stale")?;
        let result = self
            .server
            .request::<R>(params, self.timeout)
            .await
            .into_response()
            .map_err(|error| {
                match error
                    .downcast_ref::<lsp::ResponseError>()
                    .map(|error| error.code)
                {
                    Some(lsp::ResponseErrorCode::ContentModified) => anyhow!("stale"),
                    Some(lsp::ResponseErrorCode::MethodNotFound) => anyhow!("unsupported"),
                    _ => anyhow!("failed"),
                }
            })?;
        self.check(cx)?;
        ensure!(self.supports(R::METHOD, cx), "stale");
        Ok(result)
    }

    // Some Project navigation helpers open arbitrary server URIs while decoding and
    // reduce request failures to empty results. Filter before opening any target.
    async fn navigate(&self, action: &str, cx: &mut AsyncApp) -> Result<Semantic> {
        let items = match action {
            "definition" | "implementations" => {
                let params = lsp::GotoDefinitionParams {
                    text_document_position_params: self.position(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                };
                let result = if action == "definition" {
                    self.request::<request::GotoDefinition>(params, cx).await?
                } else {
                    self.request::<request::GotoImplementation>(params, cx)
                        .await?
                };
                match result {
                    None => Vec::new(),
                    Some(lsp::GotoDefinitionResponse::Scalar(item)) => vec![item],
                    Some(lsp::GotoDefinitionResponse::Array(items)) => items,
                    Some(lsp::GotoDefinitionResponse::Link(items)) => items
                        .into_iter()
                        .map(|item| {
                            lsp::Location::new(item.target_uri, item.target_selection_range)
                        })
                        .collect(),
                }
            }
            "references" => self
                .request::<request::References>(
                    lsp::ReferenceParams {
                        text_document_position: self.position(),
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                        context: lsp::ReferenceContext {
                            include_declaration: false,
                        },
                    },
                    cx,
                )
                .await?
                .unwrap_or_default(),
            _ => self.calls(action == "callers", cx).await?,
        };
        self.selection.locations(items, cx).await
    }

    async fn calls(&self, incoming: bool, cx: &mut AsyncApp) -> Result<Vec<lsp::Location>> {
        let mut items = self
            .request::<request::CallHierarchyPrepare>(
                lsp::CallHierarchyPrepareParams {
                    text_document_position_params: self.position(),
                    work_done_progress_params: Default::default(),
                },
                cx,
            )
            .await?
            .unwrap_or_default();
        let Some(item) = items.pop() else {
            return Ok(Vec::new());
        };
        ensure!(items.is_empty(), "ambiguous");
        let path = self
            .selection
            .project
            .read_with(cx, |_, cx| self.selection.target(&item.uri, false, cx))?;
        let root = self.selection.open(&path, false, cx).await?;
        root.read_with(cx, |buffer, _| {
            byte_range(&buffer.text_snapshot(), item.selection_range)
        })?;
        if incoming {
            let calls = self
                .request::<request::CallHierarchyIncomingCalls>(
                    lsp::CallHierarchyIncomingCallsParams {
                        item,
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    },
                    cx,
                )
                .await?
                .unwrap_or_default();
            Ok(calls
                .into_iter()
                .map(|call| lsp::Location::new(call.from.uri, call.from.selection_range))
                .collect())
        } else {
            let calls = self
                .request::<request::CallHierarchyOutgoingCalls>(
                    lsp::CallHierarchyOutgoingCallsParams {
                        item,
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    },
                    cx,
                )
                .await?
                .unwrap_or_default();
            Ok(calls
                .into_iter()
                .map(|call| lsp::Location::new(call.to.uri, call.to.selection_range))
                .collect())
        }
    }

    async fn signature(&self, cx: &AsyncApp) -> Result<Semantic> {
        let mut labels = Vec::new();
        if self.supports(request::SignatureHelpRequest::METHOD, cx)
            && let Some(help) = self
                .request::<request::SignatureHelpRequest>(
                    lsp::SignatureHelpParams {
                        text_document_position_params: self.position(),
                        work_done_progress_params: Default::default(),
                        context: None,
                    },
                    cx,
                )
                .await?
        {
            labels.extend(help.signatures.into_iter().map(|item| item.label));
        }
        // Signature help is often available only inside an argument list. For a
        // symbol selection, keep just the declaration from a hover code block.
        if labels.is_empty()
            && self.supports(request::HoverRequest::METHOD, cx)
            && let Some(hover) = self
                .request::<request::HoverRequest>(
                    lsp::HoverParams {
                        text_document_position_params: self.position(),
                        work_done_progress_params: Default::default(),
                    },
                    cx,
                )
                .await?
        {
            let text = match hover.contents {
                lsp::HoverContents::Scalar(value) => Some(marked_text(value)),
                lsp::HoverContents::Array(values) => values.into_iter().next().map(marked_text),
                lsp::HoverContents::Markup(value) => Some(value.value),
            };
            if let Some(text) = text
                && let Some(line) = text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with("```"))
                && line.contains('(')
                && line.contains(')')
            {
                labels.push(line.to_owned());
            }
        }
        let mut restricted = false;
        labels.retain(|label| {
            let safe = safe_label(label);
            restricted |= !safe;
            safe
        });
        let truncated = labels.len() > MAX_RESULTS;
        labels.truncate(MAX_RESULTS);
        let status = if restricted {
            "restricted"
        } else if labels.is_empty() {
            "no_match"
        } else {
            "ok"
        };
        Ok(Semantic {
            data: json!({"status":status,"signatures":labels,"truncated":truncated}),
            ..Default::default()
        })
    }
}

fn marked_text(value: lsp::MarkedString) -> String {
    match value {
        lsp::MarkedString::String(value) => value,
        lsp::MarkedString::LanguageString(value) => value.value,
    }
}

fn byte_range(snapshot: &text::BufferSnapshot, range: lsp::Range) -> Result<Range<usize>> {
    // range_from_lsp normalizes reversed endpoints for editor navigation. Edits
    // must match the exact coordinates on the wire.
    ensure!(range.start <= range.end, "stale");
    let points = language::range_from_lsp(range);
    let start = snapshot.clip_point_utf16(points.start, Bias::Left);
    let end = snapshot.clip_point_utf16(points.end, Bias::Left);
    ensure!(
        start == points.start.0 && end == points.end.0 && start <= end,
        "stale"
    );
    Ok(start.to_offset(snapshot)..end.to_offset(snapshot))
}

fn sensitive_context(snapshot: &text::BufferSnapshot, range: &Range<usize>) -> bool {
    let start = snapshot.clip_offset(range.start.saturating_sub(256), Bias::Left);
    let end = snapshot.clip_offset(
        range.end.saturating_add(256).min(snapshot.len()),
        Bias::Right,
    );
    end - start > 32 * 1024 || blocked(&snapshot.text_for_range(start..end).collect::<String>())
}

fn safe_label(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 512
        && !sensitive(text)
        && !text.contains(['/', '\\', '`', '[', ']'])
        && !text.chars().any(|character| {
            character.is_control()
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}
