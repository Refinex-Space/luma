use std::{ops::Range, sync::Arc};

use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use futures::FutureExt as _;
use gpui::{App, AppContext as _, AsyncApp, Entity, SharedString, Task, WeakEntity};
use language::{BufferEditSource, LanguageServerId};
use project::{LspAction, Project, WorktreeSettings};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use text::ToOffset as _;
use util::markdown::MarkdownCodeBlock;

use super::symbol_locator::{CodeActionStore, DENIED, STALE, SemanticDocument, UNAVAILABLE};
use crate::{
    AgentTool, EditFileTool, Thread, ToolCallEventStream, ToolInput, ToolPermissionDecision,
    decide_permission_for_path,
};

/// Preview a text-only code action for one-time user approval. Commands and file operations
/// are unavailable. Each action list can be used only once. Call get_code_actions again
/// after any edit, rejection or failed attempt.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ApplyCodeActionToolInput {
    /// The list_id returned by get_code_actions.
    pub list_id: String,
    /// The 1-based index of the code action in this list.
    pub index: u32,
}

pub struct ApplyCodeActionTool {
    project: Entity<Project>,
    code_action_store: CodeActionStore,
    thread: WeakEntity<Thread>,
}

impl ApplyCodeActionTool {
    pub fn new(
        project: Entity<Project>,
        code_action_store: CodeActionStore,
        thread: WeakEntity<Thread>,
    ) -> Self {
        Self {
            project,
            code_action_store,
            thread,
        }
    }
}

impl AgentTool for ApplyCodeActionTool {
    type Input = ApplyCodeActionToolInput;
    type Output = String;

    const NAME: &'static str = "apply_code_action";

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Edit
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            format!("{} #{}", ui::t("Code Actions"), input.index).into()
        } else {
            ui::t("Code Actions").into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| error.to_string())?;
            let pending = self
                .code_action_store
                .update(cx, |store, _| {
                    if store.as_ref()?.list_id == input.list_id {
                        store.take()
                    } else {
                        None
                    }
                })
                .ok_or("No matching code action list. Call get_code_actions again.")?;
            let index = input
                .index
                .checked_sub(1)
                .ok_or("Index must be 1 or greater.")?;
            let action = pending
                .actions
                .into_iter()
                .nth(index as usize)
                .ok_or("Invalid code action index.")?;
            let request = SemanticEdit {
                project: &self.project,
                thread: &self.thread,
                source: &pending.document,
                tool: Self::NAME,
                server_id: action.server_id,
                event_stream: &event_stream,
            };
            request.check(cx)?;
            if action.lsp_action.command().is_some() {
                return Err(EDITOR_ONLY.into());
            }
            let store = self.project.read_with(cx, |project, _| project.lsp_store());
            let resolved = store
                .update(cx, |store, cx| {
                    store.resolve_code_action(&pending.document.buffer, action, cx)
                })
                .await
                .map_err(|_| "Could not resolve the code action.")?;
            let LspAction::Action(action) = resolved.lsp_action else {
                return Err(EDITOR_ONLY.into());
            };
            if action.command.is_some() || action.disabled.is_some() {
                return Err(EDITOR_ONLY.into());
            }
            request.review(action.edit.ok_or(EDITOR_ONLY)?, cx).await
        })
    }
}

const EDITOR_ONLY: &str =
    "This action cannot be safely previewed as text edits. Use the editor to review it.";
const WRITE_DENIED: &str = "Permission denied for this semantic edit.";

pub(super) struct SemanticEdit<'a> {
    pub project: &'a Entity<Project>,
    pub thread: &'a WeakEntity<Thread>,
    pub source: &'a SemanticDocument,
    pub tool: &'static str,
    pub server_id: LanguageServerId,
    pub event_stream: &'a ToolCallEventStream,
}

struct FileEdits {
    document: SemanticDocument,
    version: Option<i32>,
    edits: Vec<(Range<usize>, String)>,
}

fn text_changes(edit: lsp::WorkspaceEdit) -> Result<Vec<lsp::TextDocumentEdit>, String> {
    match (edit.document_changes, edit.changes) {
        (None, None) => Ok(Vec::new()),
        (Some(lsp::DocumentChanges::Edits(edits)), None) => Ok(edits),
        (Some(lsp::DocumentChanges::Operations(operations)), None) => operations
            .into_iter()
            .map(|operation| match operation {
                lsp::DocumentChangeOperation::Edit(edit) => Ok(edit),
                lsp::DocumentChangeOperation::Op(_) => Err(EDITOR_ONLY.into()),
            })
            .collect(),
        (None, Some(changes)) => Ok(changes
            .into_iter()
            .map(|(uri, edits)| lsp::TextDocumentEdit {
                text_document: lsp::OptionalVersionedTextDocumentIdentifier { uri, version: None },
                edits: edits.into_iter().map(lsp::Edit::Plain).collect(),
            })
            .collect()),
        _ => Err(EDITOR_ONLY.into()),
    }
}

impl SemanticEdit<'_> {
    fn check_document(
        &self,
        document: &SemanticDocument,
        version: Option<i32>,
        cx: &App,
    ) -> Result<String, String> {
        let project = self.project.read(cx);
        let display = document.validate(project, cx)?;
        let buffer = document.buffer.read(cx);
        let store = project.lsp_store();
        let store = store.read(cx);
        if !project.is_local()
            || project.is_read_only(cx)
            || !buffer.capability().editable()
            || WorktreeSettings::get_global(cx).is_path_read_only(&document.path.path)
            || WorktreeSettings::get(Some((&document.path).into()), cx)
                .is_path_read_only(&document.path.path)
        {
            return Err(WRITE_DENIED.into());
        }
        if store.language_server_for_id(self.server_id).is_none()
            || !store
                .relevant_server_ids_for_capability_check(&self.source.buffer, cx)
                .contains(&self.server_id)
        {
            return Err(UNAVAILABLE.into());
        }
        if let Some(version) = version
            && !store.is_current_document_version(buffer, self.server_id, version)
        {
            return Err(STALE.into());
        }
        let settings = AgentSettings::get_global(cx);
        let absolute = project.absolute_path(&document.path, cx).ok_or(DENIED)?;
        for path in [
            display.as_str(),
            document.path.path.as_unix_str(),
            &absolute.to_string_lossy(),
        ] {
            for tool in [self.tool, EditFileTool::NAME] {
                if matches!(
                    decide_permission_for_path(tool, path, settings),
                    ToolPermissionDecision::Deny(_)
                ) {
                    return Err(WRITE_DENIED.into());
                }
            }
        }
        Ok(display)
    }

    pub fn check(&self, cx: &AsyncApp) -> Result<(), String> {
        self.thread
            .read_with(cx, |thread, cx| {
                if thread.project() != self.project
                    || thread.plan_read_only()
                    || self.event_stream.was_cancelled_by_user()
                    || !AgentSettings::get_global(cx)
                        .profiles
                        .get(thread.profile())
                        .is_some_and(|profile| profile.is_tool_enabled(self.tool))
                {
                    return Err(WRITE_DENIED.into());
                }
                self.check_document(self.source, None, cx)?;
                Ok(())
            })
            .map_err(|_| WRITE_DENIED)?
    }

    pub async fn review(
        &self,
        edit: lsp::WorkspaceEdit,
        cx: &mut AsyncApp,
    ) -> Result<String, String> {
        self.check(cx)?;
        let changes = text_changes(edit)?;
        if changes.len() > 50 {
            return Err(EDITOR_ONLY.into());
        }
        let mut files: Vec<FileEdits> = Vec::new();
        let mut preview = String::new();
        for change in changes {
            let absolute = change
                .text_document
                .uri
                .to_file_path()
                .map_err(|_| DENIED)?;
            let path = self
                .project
                .read_with(cx, |project, cx| {
                    let path = project.find_project_path(&absolute, cx)?;
                    (project.absolute_path(&path, cx)? == absolute).then_some(path)
                })
                .ok_or(DENIED)?;
            if files.iter().any(|file| file.document.path == path) {
                return Err(EDITOR_ONLY.into());
            }
            let document = SemanticDocument::open_path(self.project, path, cx).await?;
            let version = change.text_document.version;
            let display = cx.update(|cx| self.check_document(&document, version, cx))?;
            let snapshot = &document.snapshot;
            let mut edits = Vec::new();
            for edit in change.edits {
                let lsp::Edit::Plain(edit) = edit else {
                    return Err(EDITOR_ONLY.into());
                };
                let points = language::range_from_lsp(edit.range);
                let start = snapshot.clip_point_utf16(points.start, text::Bias::Left);
                let end = snapshot.clip_point_utf16(points.end, text::Bias::Left);
                if start != points.start.0 || end != points.end.0 || start > end {
                    return Err(STALE.into());
                }
                let range = start.to_offset(snapshot)..end.to_offset(snapshot);
                if range.len() + edit.new_text.len() + preview.len() > 32 * 1024 {
                    return Err(EDITOR_ONLY.into());
                }
                let old = snapshot.text_for_range(range.clone()).collect::<String>();
                if old != edit.new_text {
                    preview.push_str(&format!(
                        "{display}:{}:{}\n- {old:?}\n+ {:?}\n",
                        start.row + 1,
                        start.column + 1,
                        edit.new_text
                    ));
                    edits.push((range, edit.new_text));
                }
            }
            edits.sort_by_key(|(range, _)| range.start);
            if edits
                .iter()
                .zip(edits.iter().skip(1))
                .any(|(first, second)| first.0.end > second.0.start)
            {
                return Err(EDITOR_ONLY.into());
            }
            if !edits.is_empty() {
                files.push(FileEdits {
                    document,
                    version,
                    edits,
                });
            }
        }
        if files.is_empty() {
            return Ok("The language server proposed no text changes.".into());
        }
        self.check(cx)?;
        let count = files.len();
        let operation = if self.tool == ApplyCodeActionTool::NAME {
            ui::t("Code Actions")
        } else {
            ui::t("Rename Symbol")
        };
        let prompt = cx.update(|cx| {
            self.event_stream.prompt_for_decision(
                Some(format!("{operation} · {} ({count})", ui::t("Files"))),
                Some(format!(
                    "{}\n\n{}",
                    ui::t("Apply these edits to the open buffers without saving the files?"),
                    MarkdownCodeBlock {
                        tag: "diff",
                        text: &preview
                    }
                )),
                vec![
                    acp::PermissionOption::new(
                        "apply",
                        ui::t("Apply once"),
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        "cancel",
                        ui::t("Cancel"),
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                ],
                cx,
            )
        });
        let choice = futures::select_biased! {
            _ = self.event_stream.cancelled_by_user().fuse() => return Err(WRITE_DENIED.into()),
            choice = prompt.fuse() => choice.map_err(|_| WRITE_DENIED)?,
        };
        if choice.0.as_ref() != "apply" {
            return Err(WRITE_DENIED.into());
        }
        self.check(cx)?;
        // Preflight the entire set in the same foreground turn as the edits. A stale
        // target must never leave a partially applied multi-file rename.
        self.thread
            .read_with(cx, |thread, _| thread.action_log().clone())
            .map_err(|_| WRITE_DENIED)?
            .update(cx, |log, cx| {
                for file in &files {
                    self.check_document(&file.document, file.version, cx)?;
                }
                for file in files {
                    let buffer = file.document.buffer;
                    log.buffer_read(buffer.clone(), cx);
                    let diff = cx.new(|cx| acp_thread::Diff::new(buffer.clone(), cx));
                    buffer.update(cx, |buffer, cx| {
                        buffer.finalize_last_transaction();
                        buffer.start_transaction();
                        buffer.edit(file.edits, None, cx);
                        buffer.end_transaction_with_source(BufferEditSource::Agent, cx);
                        buffer.finalize_last_transaction();
                    });
                    log.buffer_edited(buffer, cx);
                    diff.update(cx, |diff, cx| diff.finalize(cx));
                    self.event_stream.update_diff(diff);
                }
                Ok::<_, String>(())
            })?;
        Ok(format!(
            "Applied text edits to {count} buffer(s). Review and save them in the editor."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_tools_reject_workspace_resource_operations() {
        let edit = serde_json::from_value::<lsp::WorkspaceEdit>(serde_json::json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///project/first.rs", "version": 1 },
                    "edits": []
                },
                { "kind": "delete", "uri": "file:///project/second.rs" }
            ]
        }))
        .expect("workspace edit");
        assert_eq!(
            text_changes(edit).expect_err("resource operation"),
            EDITOR_ONLY
        );
    }
}
