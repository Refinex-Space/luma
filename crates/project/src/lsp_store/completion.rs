use super::{Completion, CompletionSource, LspStore, ServiceDocument};
use collections::HashMap;
use futures::{
    FutureExt as _,
    future::{BoxFuture, Shared, WeakShared},
};
use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, ToOffset};
use lsp::{LanguageServer, LanguageServerId};
use parking_lot::Mutex;
use std::sync::{Arc, Weak};
use text::{Anchor, BufferSnapshot};

type Resolution = BoxFuture<'static, Result<Arc<lsp::CompletionItem>, Arc<anyhow::Error>>>;

/// A reply can finish before the UI's display delay. The document, import
/// and original providers must still belong to the same local project when
/// the editor publishes the result. No old server is kept alive by the UI.
pub struct DocumentationContext {
    project: gpui::WeakEntity<crate::Project>,
    buffer: gpui::WeakEntity<Buffer>,
    source: super::ActionSource,
    java: Option<crate::java_project::JavaSemanticState>,
    servers: HashMap<LanguageServerId, Weak<LanguageServer>>,
}

impl DocumentationContext {
    pub fn capture(
        project: &Entity<crate::Project>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<Self> {
        let owner = project.read(cx);
        if !owner.is_local() {
            return None;
        }
        let binding = owner.lsp_store();
        let store = binding.read(cx);
        let source = store.action_source(buffer, cx)?;
        let servers = store.document_servers(buffer.read(cx).remote_id());
        let java = source.document.path.as_ref().and_then(|path| {
            buffer
                .read(cx)
                .language()
                .is_some_and(|language| language.name().as_ref() == "Java")
                .then(|| owner.java_semantic_state(path.worktree_id, None))
        });
        Some(Self {
            project: project.downgrade(),
            buffer: buffer.downgrade(),
            source,
            java,
            servers,
        })
    }

    pub fn active(&self, cx: &App) -> bool {
        let (Some(project), Some(buffer)) = (self.project.upgrade(), self.buffer.upgrade()) else {
            return false;
        };
        let owner = project.read(cx);
        let binding = owner.lsp_store();
        let store = binding.read(cx);
        let registered = store.language_server_ids_for_opened_buffer(buffer.read(cx).remote_id());
        owner.is_local()
            && store.service_document(&buffer, cx).as_ref() == Some(&self.source.document)
            && self.servers.iter().all(|(id, server)| {
                registered.is_some_and(|ids| ids.contains(id)) && store.same_provider(*id, server)
            })
            && self.java.is_none_or(|expected| {
                self.source.document.path.as_ref().is_some_and(|path| {
                    owner.java_semantic_state(path.worktree_id, None) == expected
                })
            })
    }

    pub fn current(&self, cx: &App) -> bool {
        self.active(cx)
            && self
                .buffer
                .upgrade()
                .is_some_and(|buffer| buffer.read(cx).version() == self.source.version)
    }
}

/// Local protocol coordinates refer to the request text. One shared snapshot
/// also keeps positions after the primary replacement meaningful during resolve.
pub struct CompletionOrigin {
    document: ServiceDocument,
    instance: Weak<LanguageServer>,
    snapshot: Arc<BufferSnapshot>,
    position: usize,
    pending: Mutex<HashMap<usize, WeakShared<Resolution>>>,
}

impl std::fmt::Debug for CompletionOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompletionOrigin")
            .field("buffer", &self.document.buffer)
            .field("version", self.snapshot.version())
            .finish_non_exhaustive()
    }
}

impl CompletionOrigin {
    pub(super) fn new(
        document: ServiceDocument,
        instance: Weak<LanguageServer>,
        snapshot: Arc<BufferSnapshot>,
        position: Anchor,
    ) -> Self {
        let position = position.to_offset(snapshot.as_ref());
        Self {
            document,
            pending: Mutex::default(),
            instance,
            snapshot,
            position,
        }
    }

    // A selection can be confirmed while its documentation is resolving.
    // Share only the pending work for this candidate in this response. The
    // weak handle neither holds the server open nor prevents cancellation.
    pub(super) fn resolve(
        origin: Option<&Self>,
        index: usize,
        request: impl FnOnce() -> Resolution,
    ) -> Shared<Resolution> {
        let Some(origin) = origin else {
            return request().shared();
        };
        let mut pending = origin.pending.lock();
        if let Some(active) = pending.get(&index).and_then(WeakShared::upgrade) {
            return active;
        }
        let task = request().shared();
        if let Some(weak) = task.downgrade() {
            pending.insert(index, weak);
        }
        task
    }

    fn permits_command(
        &self,
        store: &LspStore,
        server: LanguageServerId,
        buffer: &Entity<Buffer>,
        mut expected: clock::Global,
        additional: Option<&text::Transaction>,
        cx: &App,
    ) -> bool {
        if let Some(transaction) = additional {
            if transaction.start != expected {
                return false;
            }
            for edit in &transaction.edit_ids {
                expected.observe(*edit);
            }
        }
        self.attached(store, server, buffer, cx)
            && buffer.read(cx).version() == expected
            && !buffer.read(cx).read_only()
    }

    pub(crate) fn snapshot(&self) -> &BufferSnapshot {
        &self.snapshot
    }

    pub(super) fn attached(
        &self,
        store: &LspStore,
        server: LanguageServerId,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> bool {
        store.same_provider(server, &self.instance)
            && store.service_document(buffer, cx).as_ref() == Some(&self.document)
            && store
                .language_server_ids_for_opened_buffer(buffer.read(cx).remote_id())
                .is_some_and(|ids| ids.contains(&server))
    }

    pub(super) fn accepts_input(&self, buffer: &Buffer, secondary: &[usize]) -> bool {
        let current = buffer.as_text_snapshot();
        if current.version() == self.snapshot.version() {
            return true;
        }
        // The server sees one cursor. Other insertions belong to the same
        // keystroke only at positions actually selected when this menu opened.
        let mut at_cursor = false;
        let mut additional = secondary.iter();
        let mut word: Option<std::ops::Range<usize>> = None;
        let snapshot = buffer.snapshot();
        for edit in current.edits_since::<usize>(self.snapshot.version()) {
            if !edit.old.is_empty() || edit.new.is_empty() {
                return false;
            }
            if edit.old.start == self.position {
                at_cursor = true;
            } else if additional.next().copied() != Some(edit.old.start) {
                return false;
            }
            if let Some(previous) = &word {
                if previous.len() != edit.new.len()
                    || !snapshot
                        .chars_for_range(previous.clone())
                        .eq(snapshot.chars_for_range(edit.new))
                {
                    return false;
                }
            } else {
                let classifier = snapshot
                    .char_classifier_at(edit.new.start)
                    .scope_context(Some(language::CharScopeContext::Completion));
                if !snapshot
                    .chars_for_range(edit.new.clone())
                    .all(|ch| classifier.is_word(ch))
                {
                    return false;
                }
                word = Some(edit.new);
            }
        }
        at_cursor && additional.next().is_none()
    }

    pub(super) fn stale_explicit_edit(&self, item: &Completion, buffer: &Buffer) -> bool {
        if !matches!(&item.source, CompletionSource::Lsp { lsp_completion, lsp_defaults, .. }
            if lsp_completion.text_edit.is_some()
                || lsp_defaults.as_ref().is_some_and(|defaults| defaults.edit_range.is_some()))
        {
            // Implicit ranges are rebased by RequestedCompletionToken.
            return false;
        }
        let range = &item.replace_range;
        let start = range.start.to_offset(self.snapshot());
        let end = range.end.to_offset(self.snapshot());
        // A provider can explicitly address a separate, still intact token.
        // Preserve that result when waiting for an unrelated slower provider.
        (start..=end).contains(&self.position)
            || buffer
                .as_text_snapshot()
                .has_edits_since_in_range(self.snapshot.version(), range.clone())
    }
}

impl LspStore {
    pub(super) fn document_servers(
        &self,
        buffer: text::BufferId,
    ) -> HashMap<LanguageServerId, Weak<LanguageServer>> {
        self.language_server_ids_for_opened_buffer(buffer)
            .into_iter()
            .flatten()
            .filter_map(|id| {
                let server = self.language_server_for_id(*id)?;
                Some((*id, Arc::downgrade(&server)))
            })
            .collect()
    }

    pub(super) fn same_provider(
        &self,
        id: LanguageServerId,
        instance: &Weak<LanguageServer>,
    ) -> bool {
        self.language_server_for_id(id).is_some_and(|active| {
            active.is_connected() && instance.ptr_eq(&Arc::downgrade(&active))
        })
    }

    pub fn completion_is_current(
        &self,
        source: &CompletionSource,
        buffer: &Entity<Buffer>,
        secondary: &[usize],
        cx: &App,
    ) -> bool {
        let CompletionSource::Lsp {
            origin: Some(origin),
            server_id,
            ..
        } = source
        else {
            return true;
        };
        origin.attached(self, *server_id, buffer, cx)
            && origin.accepts_input(buffer.read(cx), secondary)
    }
}

impl CompletionOrigin {
    /// LSP's additional edits refer to the original list, not the text after
    /// inserting the chosen item. Check the entire batch before starting an undo
    /// transaction. Edits shared with a second cursor are already satisfied.
    pub(super) fn additional_edits(
        &self,
        current: &BufferSnapshot,
        committed: &[std::ops::Range<Anchor>],
        edits: Vec<lsp::TextEdit>,
    ) -> Option<Vec<(std::ops::Range<usize>, Arc<str>)>> {
        use language::point_from_lsp;
        use text::{Bias, LineEnding};
        let original = self.snapshot();
        if original.remote_id() != current.remote_id() {
            return None;
        }
        let primary = committed
            .iter()
            .map(|range| {
                let range = range.start.to_offset(current)..range.end.to_offset(current);
                current.range_to_version(range, original.version())
            })
            .collect::<Vec<_>>();
        let mut output = Vec::with_capacity(edits.len());
        for edit in edits {
            let start = point_from_lsp(edit.range.start);
            let end = point_from_lsp(edit.range.end);
            if start.0 > end.0 {
                return None;
            }
            if original.clip_point_utf16(start, Bias::Left) != start.0
                || original.clip_point_utf16(end, Bias::Right) != end.0
            {
                // Some resolve implementations report a primary-overlapping edit
                // against the inserted text. Never apply it. Keep unrelated valid
                // edits only when that overlap is unambiguous on the new text.
                if current.clip_point_utf16(start, Bias::Left) == start.0
                    && current.clip_point_utf16(end, Bias::Right) == end.0
                    && committed.iter().any(|range| {
                        start.0.to_offset(current) < range.end.to_offset(current)
                            && range.start.to_offset(current) < end.0.to_offset(current)
                    })
                {
                    continue;
                }
                return None;
            }
            let start = start.0.to_offset(original);
            let end = end.0.to_offset(original);
            if primary
                .iter()
                .any(|range| start < range.end && range.start < end)
            {
                continue;
            }
            // A zero-width insertion touching the start must stay before the
            // primary replacement (e.g. a file-start import or a Rust borrow).
            let range = if start == end {
                let anchor = if primary.iter().any(|range| range.start == start) {
                    original.anchor_before(start)
                } else {
                    original.anchor_after(start)
                };
                let offset = anchor.to_offset(current);
                offset..offset
            } else {
                let first = original.anchor_after(start);
                let last = original.anchor_before(end);
                if !first.is_valid(current) || !last.is_valid(current) {
                    return None;
                }
                first.to_offset(current)..last.to_offset(current)
            };
            if range.start > range.end {
                return None;
            }
            let mut text = edit.new_text;
            LineEnding::normalize(&mut text);
            output.push((range, Arc::<str>::from(text)));
        }
        output.sort_by_key(|(range, _)| (range.start, range.end));
        if output
            .windows(2)
            .any(|pair| matches!(pair, [(a, _), (b, _)] if a.end > b.start || a.start == b.start))
        {
            return None;
        }
        Some(output)
    }
}

const JDT_SELECTED: &str = "java.completion.onDidSelect";

fn selection_arguments(item: &lsp::CompletionItem) -> Option<[String; 2]> {
    let command = item.command.as_ref()?;
    if command.command != JDT_SELECTED {
        return None;
    }
    let [request, proposal] = command.arguments.as_deref()? else {
        return None;
    };
    let data = item.data.as_ref()?;
    if data.get("rid")? != request || data.get("pid")? != proposal {
        return None;
    }
    let request = request.as_str()?;
    let proposal = proposal.as_str()?;
    if !request.bytes().all(|byte| byte.is_ascii_digit())
        || !proposal.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    request.parse::<i64>().ok()?;
    proposal.parse::<i32>().ok()?;
    Some([request.to_owned(), proposal.to_owned()])
}

impl LspStore {
    pub fn apply_completion_command(
        &self,
        buffer: Entity<Buffer>,
        source: CompletionSource,
        version: clock::Global,
        additional: Option<&text::Transaction>,
        cx: &mut Context<Self>,
    ) -> Option<(String, Task<anyhow::Result<crate::ProjectTransaction>>)> {
        use settings::Settings as _;

        let CompletionSource::Lsp {
            origin,
            server_id,
            lsp_completion,
            ..
        } = source
        else {
            return None;
        };
        let command = lsp_completion.command.as_ref()?;
        let available = self
            .lsp_server_capabilities
            .get(&server_id)?
            .execute_command_provider
            .as_ref()?;
        if !available.commands.contains(&command.command)
            || origin.as_ref().is_some_and(|origin| {
                !origin.permits_command(self, server_id, &buffer, version, additional, cx)
            })
        {
            return None;
        }

        if command.command == JDT_SELECTED {
            origin.as_ref()?;
            let server = self.language_server_for_id(server_id)?;
            if server.name() != crate::java_runtime::JDTLS
                || !buffer
                    .read(cx)
                    .language()
                    .is_some_and(|language| language.name().as_ref() == "Java")
            {
                return None;
            }
            let arguments = selection_arguments(&lsp_completion)?;
            let timeout = super::ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            // This fixed JDT acknowledgement only carries two original indices.
            // It never accepts a workspace edit or an arbitrary command payload.
            let request = server.request::<lsp::request::ExecuteCommand>(
                lsp::ExecuteCommandParams {
                    command: JDT_SELECTED.into(),
                    arguments: arguments
                        .into_iter()
                        .map(serde_json::Value::String)
                        .collect(),
                    ..Default::default()
                },
                timeout,
            );
            let task = cx.background_spawn(async move {
                request.await.into_response()?;
                Ok(crate::ProjectTransaction::default())
            });
            return Some((command.title.clone(), task));
        }

        let title = command.title.clone();
        let action = crate::CodeAction {
            server_id,
            range: Anchor::min_min_range_for_buffer(buffer.read(cx).remote_id()),
            lsp_action: crate::LspAction::Command(command.clone()),
            resolved: false,
        };
        Some((title, self.apply_code_action(buffer, action, false, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completion_feedback_requires_the_original_numeric_route() {
        let mut item = lsp::CompletionItem {
            data: Some(json!({"rid":"42","pid":"7"})),
            command: Some(lsp::Command {
                command: JDT_SELECTED.into(),
                arguments: Some(vec![json!("42"), json!("7")]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            selection_arguments(&item),
            Some(["42".to_string(), "7".to_string()])
        );
        for data in [
            json!(null),
            json!({"rid":42,"pid":7}),
            json!({"rid":"42","pid":"6"}),
        ] {
            item.data = Some(data);
            assert_eq!(selection_arguments(&item), None);
        }
        for invalid in ["-1", "", "1+1", "2147483648"] {
            item.data = Some(json!({"rid":"42","pid":invalid}));
            item.command.as_mut().expect("command").arguments =
                Some(vec![json!("42"), json!(invalid)]);
            assert_eq!(selection_arguments(&item), None);
        }
        item.data = Some(json!({"rid":"42","pid":"7"}));
        item.command.as_mut().expect("command").arguments =
            Some(vec![json!("42"), json!("7"), json!({})]);
        assert_eq!(selection_arguments(&item), None);
        item.command = Some(lsp::Command {
            command: "java.apply.workspaceEdit".into(),
            arguments: Some(vec![json!("42"), json!("7")]),
            ..Default::default()
        });
        assert_eq!(selection_arguments(&item), None);
    }
}
