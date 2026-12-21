use super::*;
use gpui::{Entity, WeakEntity};
use language::{Buffer, BufferEvent, BufferId, LocalFile as _};
use lsp::{Uri, notification};
use std::collections::HashMap;

const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Documents {
    files: HashMap<BufferId, Document>,
    tasks: HashMap<BufferId, Task<()>>,
    sequence: i32,
}

struct Document {
    buffer: WeakEntity<Buffer>,
    uri: Uri,
    version: clock::Global,
    server_version: i32,
    _release: gpui::Subscription,
}

impl Documents {
    pub(super) fn has_configuration(&self, cx: &App) -> bool {
        self.files.values().any(|document| {
            document.buffer.upgrade().is_some_and(|buffer| {
                buffer
                    .read(cx)
                    .file()
                    .is_some_and(|file| is_configuration_file(&file.path().as_std_path()))
            })
        })
    }

    pub(super) fn dirty(&self, cx: &App) -> bool {
        self.files.values().any(|document| {
            document
                .buffer
                .upgrade()
                .is_some_and(|buffer| buffer.read(cx).is_dirty())
        })
    }
    fn close(&mut self, id: BufferId, server: &lsp::LanguageServer) {
        self.tasks.remove(&id);
        if let Some(document) = self.files.remove(&id) {
            server
                .notify::<notification::DidCloseTextDocument>(lsp::DidCloseTextDocumentParams {
                    text_document: lsp::TextDocumentIdentifier { uri: document.uri },
                })
                .log_err();
        }
    }
}

pub(super) fn language_id(path: &Path) -> Option<&'static str> {
    if path.extension()?.to_str()? == "java" {
        return Some("java");
    }
    let name = path.file_stem()?.to_str()?;
    if !["application", "bootstrap"].iter().any(|prefix| {
        name == *prefix
            || name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
    }) {
        return None;
    }
    match path.extension()?.to_str()? {
        "yaml" | "yml" => Some("spring-boot-properties-yaml"),
        "properties" => Some("spring-boot-properties"),
        _ => None,
    }
}

impl Project {
    fn spring_target(
        &self,
        buffer: &Buffer,
        cx: &App,
    ) -> Option<(LanguageServerId, PathBuf, &'static str)> {
        let file = crate::File::from_dyn(buffer.file())?;
        if !file.is_local
            || file.is_private
            || !file.disk_state.exists()
            || buffer.len() > MAX_BYTES
        {
            return None;
        }
        let tree = file.worktree.read(cx);
        let entry = tree.entry_for_path(&file.path)?;
        let settings = source_settings(tree.id(), cx);
        if settings.is_path_excluded(&file.path)
            || settings.is_path_private(&file.path)
            || entry.is_ignored
            || entry.is_private
            || entry.is_external
            || entry.canonical_path.is_some()
        {
            return None;
        }
        let path = file.abs_path(cx);
        let slot = self.spring_project(tree.id())?;
        let language = language_id(&path).or_else(|| {
            (path.extension()?.to_str()? == "properties"
                && slot
                    .configuration
                    .index
                    .as_ref()?
                    .module_for(&path)
                    .is_some())
            .then_some("spring-boot-properties")
        })?;
        if !slot.serving() || !slot.supports_document(&path) {
            return None;
        }
        Some((slot.jdt, path, language))
    }

    pub(super) fn sync_spring_buffers(&mut self, jdt: LanguageServerId, cx: &mut Context<Self>) {
        self.prune_spring_documents(cx);
        let buffers = self.buffer_store.read(cx).buffers().collect::<Vec<_>>();
        for buffer in buffers {
            if self
                .spring_target(buffer.read(cx), cx)
                .is_some_and(|(id, ..)| id == jdt)
            {
                self.send_spring_document(&buffer, false, cx).log_err();
            }
        }
    }

    pub(crate) fn prune_spring_documents(&mut self, cx: &App) {
        let mut closed = Vec::new();
        for (jdt, slot) in &self.spring.slots {
            for (id, document) in &slot.documents.files {
                if !document.buffer.upgrade().is_some_and(|buffer| {
                    self.spring_target(buffer.read(cx), cx)
                        .is_some_and(|(target, ..)| target == *jdt)
                }) {
                    closed.push((*jdt, *id));
                }
            }
        }
        for (jdt, id) in closed {
            if let Some(slot) = self.spring.slots.get_mut(&jdt)
                && let Some(connection) = &slot.connection
            {
                slot.documents.close(id, &connection.server);
            }
        }
    }

    pub(crate) fn spring_buffer_event(
        &mut self,
        buffer: &Entity<Buffer>,
        event: Option<&BufferEvent>,
        cx: &mut Context<Self>,
    ) {
        if self.spring.slots.is_empty()
            || !matches!(
                event,
                None | Some(
                    BufferEvent::Edited { .. }
                        | BufferEvent::Reloaded
                        | BufferEvent::Saved
                        | BufferEvent::FileHandleChanged
                )
            )
        {
            return;
        }
        let id = buffer.read(cx).remote_id();
        let target = self.spring_target(buffer.read(cx), cx);
        if target.is_none() || matches!(event, Some(BufferEvent::FileHandleChanged)) {
            for slot in self.spring.slots.values_mut() {
                if let Some(connection) = &slot.connection {
                    slot.documents.close(id, &connection.server);
                }
            }
        }
        let Some((jdt, path, language)) = target else {
            return;
        };
        if language != "java" {
            if matches!(event, Some(BufferEvent::Saved | BufferEvent::Reloaded)) {
                self.configuration_changed(jdt, cx);
            }
            if let Some(slot) = self.spring.slots.get(&jdt) {
                let tree = slot.tree;
                if matches!(event, Some(BufferEvent::Edited { .. })) {
                    if let Some(server) = slot.server_id() {
                        self.lsp_store.update(cx, |store, cx| {
                            store.clear_local_diagnostic_source(server, cx)
                        });
                    }
                } else {
                    self.refresh_configuration(tree, cx);
                }
            }
        }
        if language == "java"
            && matches!(event, Some(BufferEvent::Saved | BufferEvent::Reloaded))
            && let Some(slot) = self.spring.slots.get(&jdt)
            && let Some(server) = slot.server_id()
            && let Some(module) = slot.module(&path)
        {
            self.spring_index_changed(jdt, server, BTreeSet::from([module.name.clone()]), cx);
        }
        let Some(slot) = self.spring.slots.get_mut(&jdt) else {
            return;
        };
        let buffer = buffer.downgrade();
        let save = matches!(event, Some(BufferEvent::Saved));
        let edited = matches!(event, Some(BufferEvent::Edited { .. }));
        slot.documents.tasks.insert(
            id,
            cx.spawn(async move |project, cx| {
                if edited {
                    cx.background_executor()
                        .timer(Duration::from_millis(125))
                        .await;
                }
                if let Some(buffer) = buffer.upgrade() {
                    project
                        .update(cx, |project, cx| {
                            project.send_spring_document(&buffer, save, cx)
                        })
                        .and_then(|result| result)
                        .log_err();
                }
            }),
        );
    }

    fn send_spring_document(
        &mut self,
        buffer: &Entity<Buffer>,
        save: bool,
        cx: &mut Context<Self>,
    ) -> Result<Arc<Connection>> {
        let (jdt, path, language) = self
            .spring_target(buffer.read(cx), cx)
            .context("Spring document unavailable")?;
        self.require_spring_access(jdt, cx)?;
        let slot = self
            .spring
            .slots
            .get_mut(&jdt)
            .context("Spring session closed")?;
        let connection = slot
            .connection
            .clone()
            .context("Spring Tools unavailable")?;
        let document = buffer.read(cx);
        let id = document.remote_id();
        let uri = Uri::from_file_path(&path)
            .ok()
            .context("Invalid Spring URI")?;
        let version = document.version();
        let documents = &mut slot.documents;
        if documents.files.get(&id).is_some_and(|open| open.uri != uri) {
            documents.close(id, &connection.server);
        }
        if let Some(previous) = documents.files.get_mut(&id) {
            if previous.version != version {
                documents.sequence = documents
                    .sequence
                    .checked_add(1)
                    .context("Spring document version exhausted")?;
                connection
                    .server
                    .notify::<notification::DidChangeTextDocument>(
                        lsp::DidChangeTextDocumentParams {
                            text_document: lsp::VersionedTextDocumentIdentifier {
                                uri: uri.clone(),
                                version: documents.sequence,
                            },
                            content_changes: vec![lsp::TextDocumentContentChangeEvent {
                                range: None,
                                range_length: None,
                                text: document.text(),
                            }],
                        },
                    )?;
                previous.version = version;
                previous.server_version = documents.sequence;
            }
        } else {
            documents.sequence = documents
                .sequence
                .checked_add(1)
                .context("Spring document version exhausted")?;
            connection
                .server
                .notify::<notification::DidOpenTextDocument>(lsp::DidOpenTextDocumentParams {
                    text_document: lsp::TextDocumentItem {
                        uri: uri.clone(),
                        language_id: language.to_owned(),
                        version: documents.sequence,
                        text: document.text(),
                    },
                })?;
            let subscription = cx.observe_release(buffer, move |project, _, _| {
                if let Some(slot) = project.spring.slots.get_mut(&jdt)
                    && let Some(connection) = &slot.connection
                {
                    slot.documents.close(id, &connection.server);
                }
            });
            documents.files.insert(
                id,
                Document {
                    buffer: buffer.downgrade(),
                    uri: uri.clone(),
                    version,
                    server_version: documents.sequence,
                    _release: subscription,
                },
            );
        }
        if save {
            connection
                .server
                .notify::<notification::DidSaveTextDocument>(lsp::DidSaveTextDocumentParams {
                    text_document: lsp::TextDocumentIdentifier { uri },
                    text: None,
                })?;
        }
        Ok(connection)
    }
}

use crate::{
    Completion, CompletionGroup, CompletionResponse, CompletionSource, Hover, HoverBlock,
    HoverBlockKind, Location, LocationLink, ProjectPath,
};
use language::{Bias, CodeLabel, ToPointUtf16, point_from_lsp, point_to_lsp};
use text::{Anchor, PointUtf16};

struct Query {
    tree: WorktreeId,
    jdt: LanguageServerId,
    server: LanguageServerId,
    revision: u64,
    buffer: Entity<Buffer>,
    path: PathBuf,
    uri: Uri,
    version: clock::Global,
    position: lsp::Position,
    language: &'static str,
}

impl Query {
    fn new(
        project: &Project,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &App,
    ) -> Option<Self> {
        let (jdt, path, language) = project.spring_target(buffer.read(cx), cx)?;
        let slot = project.spring.slots.get(&jdt)?;
        Some(Self {
            tree: slot.tree,
            jdt,
            server: slot.server_id()?,
            revision: slot.revision,
            uri: Uri::from_file_path(&path).ok()?,
            path,
            buffer: buffer.clone(),
            version: buffer.read(cx).version(),
            position: point_to_lsp(position),
            language,
        })
    }
    fn current<'a>(&self, project: &'a Project, cx: &mut App) -> Option<&'a SpringProject> {
        let slot = project.spring_project(self.tree)?;
        if slot.jdt != self.jdt
            || slot.revision != self.revision
            || slot.server_id() != Some(self.server)
            || self.version != self.buffer.read(cx).version()
            || project.spring_target(self.buffer.read(cx), cx)?.1 != self.path
            || project.require_spring_access(self.jdt, cx).is_err()
        {
            return None;
        }
        Some(slot)
    }
    fn prepare(&self, project: &mut Project, cx: &mut Context<Project>) -> Option<Arc<Connection>> {
        self.current(project, cx)?;
        project
            .send_spring_document(&self.buffer, false, cx)
            .log_err()
    }
    fn params(&self) -> lsp::TextDocumentPositionParams {
        lsp::TextDocumentPositionParams {
            text_document: lsp::TextDocumentIdentifier {
                uri: self.uri.clone(),
            },
            position: self.position,
        }
    }
}

const INTERACTIVE_TIMEOUT: Duration = Duration::from_millis(950);

fn checked_range(buffer: &Buffer, range: lsp::Range) -> Option<std::ops::Range<Anchor>> {
    let start = point_from_lsp(range.start);
    let end = point_from_lsp(range.end);
    if range.start > range.end
        || buffer.clip_point_utf16(start, Bias::Left) != start.0
        || buffer.clip_point_utf16(end, Bias::Right) != end.0
    {
        return None;
    }
    Some(buffer.anchor_after(start.0)..buffer.anchor_before(end.0))
}

fn restricted_context(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '.' | '-' | '_'))
        .filter(|token| !token.is_empty())
        .any(super::configuration::sensitive)
}

fn filter_spring_item(
    mut item: lsp::CompletionItem,
    restricted: bool,
    key_range: Option<lsp::Range>,
) -> Option<lsp::CompletionItem> {
    if restricted || restricted_context(&item.label) {
        item.detail = None;
        item.documentation = None;
        let (edit, range) = match item.text_edit.as_ref()? {
            lsp::CompletionTextEdit::Edit(edit) => (&edit.new_text, edit.range),
            lsp::CompletionTextEdit::InsertAndReplace(edit) => (&edit.new_text, edit.replace),
        };
        if range != key_range? {
            return None;
        }
        // Keep the key edit without accepting a supplied default or a value
        // derived from the local environment.
        let key = edit.trim_end().trim_end_matches([':', '=']).trim_end();
        if !super::configuration::valid_key(&item.label)
            || !super::configuration::valid_key(key)
            || !(item.label == key || item.label.ends_with(&format!(".{key}")))
        {
            return None;
        }
    }
    Some(item)
}

fn sensitive_line(buffer: &Buffer, position: lsp::Position) -> bool {
    let line = buffer.point_utf16_to_offset(PointUtf16::new(position.line, 0));
    let text = buffer
        .text_for_range(line..buffer.len())
        .flat_map(str::chars)
        .take(2048)
        .take_while(|&c| c != '\n')
        .collect::<String>();
    restricted_context(&text)
}

fn completion(
    buffer: &Buffer,
    position: lsp::Position,
    item: lsp::CompletionItem,
) -> Option<Completion> {
    let edit = item.text_edit.as_ref()?;
    let snapshot = buffer.snapshot();
    let parsed = crate::lsp_command::parse_completion_text_edit(edit, &snapshot).ok()?;
    let range = match edit {
        lsp::CompletionTextEdit::Edit(edit) => edit.range,
        lsp::CompletionTextEdit::InsertAndReplace(edit) => edit.replace,
    };
    // Spring extensions can return VS Code command chains. Only a local plain
    // edit of the token being completed is portable to this editor.
    if range.start > position
        || range.end < position
        || range.start.line != range.end.line
        || range.start > range.end
        || item.insert_text_format == Some(lsp::InsertTextFormat::SNIPPET)
        || item
            .additional_text_edits
            .as_ref()
            .is_some_and(|edits| !edits.is_empty())
        || item.label.is_empty()
        || item.label.chars().any(char::is_control)
        || parsed.new_text.contains('\0')
        || parsed.new_text.len() > 65536
    {
        return None;
    }
    let mut docs = item.detail.unwrap_or_default();
    if let Some(value) = item.documentation {
        if !docs.is_empty() {
            docs.push('\n');
        }
        docs.push_str(&match value {
            lsp::Documentation::String(text) => text,
            lsp::Documentation::MarkupContent(data) => data.value,
        });
    }
    Some(Completion {
        match_start: Some(parsed.replace_range.start),
        replace_range: parsed.replace_range,
        new_text: parsed.new_text,
        label: CodeLabel::plain(item.label, None),
        documentation: (!docs.is_empty())
            .then(|| crate::lsp_store::CompletionDocumentation::MultiLinePlainText(docs.into())),
        source: CompletionSource::Custom,
        icon_path: None,
        icon_color: None,
        snippet_deduplication_key: None,
        insert_text_mode: item.insert_text_mode,
        confirm: None,
        group: Some(CompletionGroup {
            key: "spring-tools".into(),
            label: Some("Spring Tools".into()),
        }),
    })
}

fn property_key(buffer: &Buffer, position: lsp::Position) -> Option<String> {
    let point = point_from_lsp(position);
    if buffer.clip_point_utf16(point, Bias::Left) != point.0 || position.character > 1024 {
        return None;
    }
    let end = buffer.point_utf16_to_offset(point.0);
    let start = buffer.point_utf16_to_offset(PointUtf16::new(position.line, 0));
    let key: String = buffer.text_for_range(start..end).collect();
    let key = key.trim_start();
    (!key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_')))
    .then(|| key.to_string())
}

fn complete_separator(text: &mut String, label: &str, separator: &str) {
    // The server may return only a key while its type index is starting.
    // Change plain key edits only, never service-supplied values.
    if text == label
        || text.strip_suffix('=') == Some(label)
        || text.strip_suffix(": ") == Some(label)
        || text.strip_suffix(':') == Some(label)
    {
        text.truncate(label.len());
        text.push_str(separator);
    }
}

fn local_properties(
    slot: &SpringProject,
    query: &Query,
    buffer: &Buffer,
    items: &mut Vec<Completion>,
) {
    if query.language == "java" {
        return;
    }
    let Some(index) = slot.index.as_ref() else {
        return;
    };
    let Some(module) = slot.module(&query.path) else {
        return;
    };
    let Some(key) = property_key(buffer, query.position) else {
        return;
    };
    let Some(column) = query
        .position
        .character
        .checked_sub(key.encode_utf16().count() as u32)
    else {
        return;
    };
    let range = lsp::Range::new(
        lsp::Position::new(query.position.line, column),
        query.position,
    );
    let mut seen = items
        .iter()
        .map(|item| item.label.text.to_string())
        .collect::<BTreeSet<_>>();
    let yaml = query.language == "spring-boot-properties-yaml";
    let prefix = if yaml {
        let Some(parent) = super::configuration::editor::yaml_parent(buffer, query.position, &key)
        else {
            return;
        };
        parent
    } else {
        String::new()
    };
    let mut suggestions = slot.configuration.suggestions(&module.name, &prefix, &key);
    if !yaml {
        suggestions.extend(
            index
                .properties_for(&module.name)
                .into_iter()
                .filter(|p| p.name.starts_with(&key))
                .map(|p| (p.name.clone(), format!("{} · {}", p.ty, p.module))),
        );
    }
    let line = point_from_lsp(query.position);
    let token_end = buffer.point_utf16_to_offset(line.0);
    let suffix = buffer
        .text_for_range(token_end..buffer.len())
        .flat_map(str::chars)
        .take(128)
        .take_while(|&c| c != '\n')
        .find(|c| !c.is_whitespace());
    let separator = if matches!(suffix, Some('=' | ':')) {
        ""
    } else if yaml {
        ": "
    } else {
        "="
    };
    for (label, detail) in suggestions {
        if !seen.insert(label.clone()) {
            if let Some(existing) = items.iter_mut().find(|item| item.label.text == label)
                && !restricted_context(&label)
            {
                if buffer
                    .text_for_range(existing.replace_range.clone())
                    .collect::<String>()
                    == key
                {
                    complete_separator(&mut existing.new_text, &label, separator);
                }
                existing.documentation = Some(
                    crate::lsp_store::CompletionDocumentation::MultiLinePlainText(detail.into()),
                );
            }
            continue;
        }
        let suggestion = lsp::CompletionItem {
            label: label.clone(),
            detail: Some(detail),
            text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                range,
                new_text: format!("{label}{separator}"),
            })),
            ..Default::default()
        };
        if let Some(item) = completion(buffer, query.position, suggestion) {
            items.push(item);
        }
    }
}

impl Project {
    pub(crate) fn spring_completions(
        &self,
        buffer: &Entity<Buffer>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) -> Option<Task<Option<CompletionResponse>>> {
        if self.spring.slots.is_empty()
            || !language::language_settings::LanguageSettings::for_buffer(buffer.read(cx), cx)
                .completions
                .lsp
        {
            return None;
        }
        let query = Query::new(
            self,
            buffer,
            anchor.to_point_utf16(buffer.read(cx).as_text_snapshot()),
            cx,
        )?;
        Some(cx.spawn(async move |project, cx| {
            let server = project
                .update(cx, |project, cx| query.prepare(project, cx))
                .ok()??;
            let prepare = if query.language != "java" {
                project
                    .update(cx, |project, cx| {
                        let slot = query.current(project, cx)?;
                        property_key(query.buffer.read(cx), query.position)?;
                        slot.configuration.prepare_completions(
                            slot.module(&query.path)?,
                            slot.snapshot.root.clone(),
                            cx,
                        )
                    })
                    .ok()
                    .flatten()
            } else {
                None
            };
            let result = server
                .server
                .request::<lsp::request::Completion>(
                    lsp::CompletionParams {
                        text_document_position: query.params(),
                        context: None,
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    },
                    INTERACTIVE_TIMEOUT,
                )
                .await
                .into_response()
                .ok()
                .flatten();
            project
                .update(cx, |project, cx| query.current(project, cx).map(|_| ()))
                .ok()??;
            let mut items = match result {
                Some(lsp::CompletionResponse::Array(items)) => items,
                Some(lsp::CompletionResponse::List(list)) => list.items,
                None => Vec::new(),
            };
            // Resolve the leading, server-ranked suggestions in parallel. Remaining
            // items keep their safe primary edits, never client-specific commands.
            // Jandex may need to load the project type index for the first
            // property. An unresolved key lacks the service's separator and type.
            let timeout = if query.language == "java" {
                Duration::from_millis(350)
            } else {
                Duration::from_secs(8)
            };
            let resolve = items
                .iter()
                .take(8)
                .enumerate()
                .filter(|(_, item)| item.data.is_some())
                .map(|(index, item)| {
                    let task = server
                        .server
                        .request::<lsp::request::ResolveCompletionItem>(item.clone(), timeout);
                    async move { (index, task.await.into_response()) }
                });
            for (index, result) in futures::future::join_all(resolve).await {
                if let Ok(resolved) = result
                    && let Some(item) = items.get_mut(index)
                    && resolved.label == item.label
                {
                    *item = resolved;
                }
            }
            if let Some(prepare) = prepare {
                prepare.await;
            }
            project
                .update(cx, |project, cx| {
                    let slot = query.current(project, cx)?;
                    let buffer = query.buffer.read(cx);
                    let restricted = sensitive_line(buffer, query.position);
                    let key_range = (query.language != "java")
                        .then(|| property_key(buffer, query.position))
                        .flatten()
                        .and_then(|key| {
                            let column = query
                                .position
                                .character
                                .checked_sub(key.encode_utf16().count() as u32)?;
                            Some(lsp::Range::new(
                                lsp::Position::new(query.position.line, column),
                                query.position,
                            ))
                        });
                    let mut completions = items
                        .into_iter()
                        .filter_map(|item| filter_spring_item(item, restricted, key_range))
                        .take(1000)
                        .filter_map(|item| completion(buffer, query.position, item))
                        .collect::<Vec<_>>();
                    local_properties(slot, &query, buffer, &mut completions);
                    (!completions.is_empty()).then_some(CompletionResponse {
                        completions,
                        display_options: Default::default(),
                        is_incomplete: true,
                    })
                })
                .ok()
                .flatten()
        }))
    }

    pub(crate) fn spring_hover(
        &self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Option<Task<Option<Hover>>> {
        if self.spring.slots.is_empty() {
            return None;
        }
        let query = Query::new(self, buffer, position, cx)?;
        Some(cx.spawn(async move |project, cx| {
            let server = project
                .update(cx, |project, cx| query.prepare(project, cx))
                .ok()??;
            let response = server
                .server
                .request::<lsp::request::HoverRequest>(
                    lsp::HoverParams {
                        text_document_position_params: query.params(),
                        work_done_progress_params: Default::default(),
                    },
                    INTERACTIVE_TIMEOUT,
                )
                .await
                .into_response()
                .ok()
                .flatten();
            project
                .update(cx, |project, cx| {
                    let slot = query.current(project, cx)?;
                    let text = query.buffer.read(cx);
                    let mut contents = Vec::new();
                    let mut range = None;
                    let local = slot
                        .configuration
                        .index
                        .as_ref()
                        .filter(|_| !text.is_dirty())
                        .and_then(|config| config.hover(&query.path, query.position));
                    if let Some(message) = local {
                        contents.push(HoverBlock {
                            text: message,
                            kind: HoverBlockKind::PlainText,
                        });
                    } else if let Some(hover) = response
                        && !sensitive_line(text, query.position)
                    {
                        let marked = |item: lsp::MarkedString| match item {
                            lsp::MarkedString::String(text) => text,
                            lsp::MarkedString::LanguageString(item) => item.value,
                        };
                        let message = match hover.contents {
                            lsp::HoverContents::Scalar(item) => marked(item),
                            lsp::HoverContents::Array(items) => {
                                items.into_iter().map(marked).collect::<Vec<_>>().join("\n")
                            }
                            lsp::HoverContents::Markup(markup) => markup.value,
                        };
                        if !message.trim().is_empty() && !restricted_context(&message) {
                            contents.push(HoverBlock {
                                text: message,
                                kind: HoverBlockKind::PlainText,
                            });
                            range = hover.range.and_then(|range| checked_range(text, range));
                        }
                    }
                    if let Some(index) = &slot.index
                        && !text.is_dirty()
                    {
                        for (bean, point) in index.injections_at(&query.path, query.position) {
                            if point.value {
                                continue;
                            }
                            let candidates = index.candidates(point);
                            let names = candidates
                                .iter()
                                .take(12)
                                .map(|item| item.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            if !names.is_empty() {
                                contents.push(HoverBlock {
                                    text: format!(
                                        "Spring · {}.{} → {names} ({})",
                                        bean.name,
                                        point.name,
                                        i18n::t("Static candidates")
                                    ),
                                    kind: HoverBlockKind::PlainText,
                                });
                            }
                        }
                    }
                    (!contents.is_empty()).then_some(Hover {
                        contents,
                        range,
                        language: text.language().cloned(),
                    })
                })
                .ok()
                .flatten()
        }))
    }

    pub fn open_spring_location(
        &mut self,
        tree: WorktreeId,
        revision: u64,
        index: &Arc<BeanIndex>,
        location: beans::Location,
        cx: &mut Context<Self>,
    ) -> Task<Result<Location>> {
        self.open_verified_spring_location(tree, revision, index, location, None, cx)
    }

    pub(super) fn open_verified_spring_location(
        &mut self,
        tree: WorktreeId,
        revision: u64,
        index: &Arc<BeanIndex>,
        location: beans::Location,
        configuration: Option<Arc<super::configuration::ConfigurationIndex>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Location>> {
        let index = index.clone();
        let fs = self.fs().clone();
        cx.spawn(async move |project, cx| {
            let current = |project: &Project, cx: &mut App| -> Result<(ProjectPath, Arc<Path>)> {
                let slot = project.spring_project(tree).context("No Spring project")?;
                if let Some(current) = &configuration {
                    ensure!(
                        slot.configuration_generation() == current.generation
                            && slot
                                .configuration
                                .index
                                .as_ref()
                                .is_some_and(|index| Arc::ptr_eq(current, index)),
                        "Spring configuration changed"
                    );
                }
                // This route is also used by definitions in clean Java files.
                // A dirty, unrelated properties buffer must not block them. The
                // selected target's saved state is checked after it opens.
                ensure!(
                    slot.serving()
                        && matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete)
                        && slot.revision == revision
                        && slot
                            .index
                            .as_ref()
                            .is_some_and(|active| Arc::ptr_eq(active, &index)),
                    "Spring index changed"
                );
                project.require_spring_access(slot.jdt, cx)?;
                let tree_handle = project
                    .worktree_for_id(tree, cx)
                    .context("Spring worktree closed")?;
                let target = tree_handle.read(cx);
                let path: Arc<util::rel_path::RelPath> = util::rel_path::RelPath::new(
                    location.path.strip_prefix(target.abs_path().as_ref())?,
                    target.path_style(),
                )?
                .into();
                ensure!(
                    target.is_visible()
                        && target.is_local()
                        && slot.supports_document(&location.path)
                        && (language_id(&location.path).is_some()
                            || configuration.is_some()
                                && location
                                    .path
                                    .extension()
                                    .is_some_and(|ext| ext == "properties" || ext == "json"))
                        && graph::visible_source(
                            &target.snapshot(),
                            source_settings(tree, cx),
                            &target.abs_path(),
                            &location.path
                        ),
                    "Invalid Spring navigation target"
                );
                Ok((
                    ProjectPath {
                        worktree_id: tree,
                        path,
                    },
                    target.abs_path(),
                ))
            };
            let (path, root) = project.update(cx, |project, cx| current(project, cx))??;
            let canonical = fs.canonicalize(&location.path).await?;
            ensure!(
                canonical.strip_prefix(fs.canonicalize(&root).await?)?
                    == location.path.strip_prefix(root.as_ref())?,
                "External Spring target"
            );
            let buffer = project
                .update(cx, |project, cx| {
                    ensure!(
                        current(project, cx)? == (path.clone(), root.clone()),
                        "Spring project changed"
                    );
                    Ok::<_, anyhow::Error>(project.open_buffer(path.clone(), cx))
                })??
                .await?;
            project.update(cx, |project, cx| {
                current(project, cx)?;
                let text = buffer.read(cx);
                ensure!(
                    text.file()
                        .and_then(|file| file.as_local())
                        .is_some_and(|file| file.abs_path(cx) == location.path)
                        && text.file().is_some_and(|file| !file.is_private())
                        && !text.is_dirty(),
                    "Spring location has unsaved changes"
                );
                let range =
                    checked_range(text, location.range).context("Invalid Spring location")?;
                Ok(Location { buffer, range })
            })?
        })
    }

    pub(crate) fn spring_definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        cx: &mut Context<Self>,
    ) -> Option<Task<Vec<LocationLink>>> {
        if self.spring.slots.is_empty() {
            return None;
        }
        let query = Query::new(self, buffer, position, cx)?;
        Some(cx.spawn(async move |project, cx| {
            let Some(server) = project
                .update(cx, |project, cx| query.prepare(project, cx))
                .ok()
                .flatten()
            else {
                return vec![];
            };
            let task = project
                .update(cx, |project, cx| {
                    let slot = query.current(project, cx)?;
                    if query.buffer.read(cx).is_dirty() {
                        return None;
                    }
                    let relevant = query.language != "java"
                        || slot.configuration.index.is_some()
                        || slot.index.as_ref()?.beans.iter().any(|bean| {
                            bean.location.path == query.path
                                && (bean.injections.iter().any(|p| p.value)
                                    || bean.annotations.iter().any(|annotation| {
                                        annotation.ty.ends_with("ConfigurationProperties")
                                            || annotation.ty.ends_with(".PropertySource")
                                    }))
                        });
                    relevant.then(|| project.spring_configuration(query.tree, cx))
                })
                .ok()
                .flatten();
            if let Some(task) = task
                && let Ok(index) = task.await
            {
                let targets = index.targets(&query.path, query.position);
                if !targets.is_empty() {
                    let mut links = Vec::new();
                    for target in targets.into_iter().take(32) {
                        let Ok(open) = project.update(cx, |project, cx| {
                            project.open_configuration_location(query.tree, &index, target, cx)
                        }) else {
                            return vec![];
                        };
                        if let Ok(target) = open.await {
                            links.push(LocationLink {
                                origin: None,
                                target,
                            });
                        }
                    }
                    if project
                        .update(cx, |project, cx| {
                            query.current(project, cx).is_some_and(|slot| {
                                slot.configuration_generation() == index.generation
                            })
                        })
                        .unwrap_or(false)
                    {
                        return links;
                    }
                    return vec![];
                }
            }
            let response = server
                .server
                .request::<lsp::request::GotoDefinition>(
                    lsp::GotoDefinitionParams {
                        text_document_position_params: query.params(),
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    },
                    INTERACTIVE_TIMEOUT,
                )
                .await
                .into_response()
                .ok()
                .flatten();
            let Ok(Some((index, targets))) = project.update(cx, |project, cx| {
                let slot = query.current(project, cx)?;
                let index = slot.index.clone()?;
                let mut targets = Vec::new();
                let links = match response {
                    Some(lsp::GotoDefinitionResponse::Link(links)) => links
                        .into_iter()
                        .map(|link| {
                            lsp::Location::new(link.target_uri, link.target_selection_range)
                        })
                        .collect(),
                    Some(lsp::GotoDefinitionResponse::Scalar(item)) => vec![item],
                    Some(lsp::GotoDefinitionResponse::Array(items)) => items,
                    None => vec![],
                };
                for target in links {
                    if target.uri.scheme() == "file"
                        && target.uri.host().is_none()
                        && target.uri.query().is_none()
                        && target.uri.fragment().is_none()
                        && let Ok(path) = target.uri.to_file_path()
                    {
                        targets.push(beans::Location {
                            path,
                            range: target.range,
                        });
                    }
                }
                if targets.is_empty() && !query.buffer.read(cx).is_dirty() {
                    for (_, injection) in index.injections_at(&query.path, query.position) {
                        targets.extend(
                            index
                                .candidates(injection)
                                .into_iter()
                                .map(|bean| bean.location.clone()),
                        );
                    }
                }
                Some((index, targets))
            }) else {
                return vec![];
            };
            let mut results = Vec::new();
            for target in targets.into_iter().take(32) {
                let Ok(open) = project.update(cx, |project, cx| {
                    project.open_spring_location(query.tree, query.revision, &index, target, cx)
                }) else {
                    break;
                };
                if let Ok(target) = open.await {
                    results.push(LocationLink {
                        origin: None,
                        target,
                    });
                }
            }
            if !project
                .update(cx, |project, cx| query.current(project, cx).is_some())
                .unwrap_or(false)
            {
                results.clear();
            }
            results
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spring_plain_key_completion_preserves_existing_separators_and_values() {
        for (initial, label, separator, expected) in [
            ("server.port", "server.port", "=", "server.port="),
            ("server.port=", "server.port", "", "server.port"),
            ("port", "port", ": ", "port: "),
            ("port: ", "port", "", "port"),
            ("port: 8080", "port", ": ", "port: 8080"),
        ] {
            let mut text = initial.to_owned();
            complete_separator(&mut text, label, separator);
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn configuration_service_does_not_reintroduce_private_values() {
        let mut item = lsp::CompletionItem {
            label: "app.pin".into(),
            detail: Some("private-marker".into()),
            documentation: Some(lsp::Documentation::String("private-marker".into())),
            text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                range: Default::default(),
                new_text: "app.pin=".into(),
            })),
            ..Default::default()
        };
        let safe =
            filter_spring_item(item.clone(), false, Some(Default::default())).expect("key only");
        assert!(safe.detail.is_none() && safe.documentation.is_none());
        item.text_edit = Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
            range: Default::default(),
            new_text: "app.pin=private-marker".into(),
        }));
        assert!(filter_spring_item(item, false, Some(Default::default())).is_none());
        assert!(restricted_context("app.encryption-key = hidden"));
        let numeric = lsp::CompletionItem {
            label: "42".into(),
            text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                range: Default::default(),
                new_text: "42".into(),
            })),
            ..Default::default()
        };
        assert!(filter_spring_item(numeric, true, None).is_none());
    }
    #[test]
    fn spring_configuration_language_ids_are_scoped() {
        for (file, id) in [
            ("application.properties", "spring-boot-properties"),
            ("application-local.yml", "spring-boot-properties-yaml"),
            ("bootstrap.yaml", "spring-boot-properties-yaml"),
            ("Web.java", "java"),
        ] {
            assert_eq!(language_id(Path::new(file)), Some(id));
        }
        for file in [
            "ordinary.yaml",
            "secret.properties",
            "application-.yml",
            "application-prod.yml.txt",
        ] {
            assert!(language_id(Path::new(file)).is_none());
        }
    }
}
