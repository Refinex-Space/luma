use std::sync::Arc;

use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task, WeakEntity};
use project::{Project, project_settings::ProjectSettings};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use text::ToPointUtf16 as _;

use super::apply_code_action_tool::SemanticEdit;
use super::symbol_locator::{DENIED, SymbolLocator};
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};

/// Preview a language server symbol rename across project files. Only text edits are
/// supported. The user must approve each rename. Edited buffers are left unsaved for review.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RenameToolInput {
    /// The symbol to rename.
    pub symbol: SymbolLocator,

    /// The new name for the symbol.
    pub new_name: String,
}

pub struct RenameTool {
    project: Entity<Project>,
    thread: WeakEntity<Thread>,
}

impl RenameTool {
    pub fn new(project: Entity<Project>, thread: WeakEntity<Thread>) -> Self {
        Self { project, thread }
    }
}

impl AgentTool for RenameTool {
    type Input = RenameToolInput;
    type Output = String;

    const NAME: &'static str = "rename_symbol";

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
            format!(
                "{} · {} → {}",
                ui::t("Rename Symbol"),
                util::markdown::MarkdownInlineCode(&input.symbol.symbol_name),
                util::markdown::MarkdownInlineCode(&input.new_name)
            )
            .into()
        } else {
            ui::t("Rename Symbol").into()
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
            if input.new_name.trim().is_empty() || input.new_name.chars().any(char::is_control) {
                return Err("Provide a non-empty new symbol name.".into());
            }
            let resolved = input.symbol.resolve(&self.project, cx).await?;
            let document = &resolved.document;
            let server = document.server(
                &self.project,
                |capabilities| {
                    !matches!(
                        capabilities.rename_provider,
                        None | Some(lsp::OneOf::Left(false))
                    )
                },
                cx,
            )?;
            let request = SemanticEdit {
                project: &self.project,
                thread: &self.thread,
                source: document,
                tool: Self::NAME,
                server_id: server.server_id(),
                event_stream: &event_stream,
            };
            request.check(cx)?;
            // Project::perform_rename applies resource operations while deserializing the
            // response, before the user can review the target list.
            let (absolute, timeout) = self.project.read_with(cx, |project, cx| {
                (
                    project.absolute_path(&document.path, cx),
                    ProjectSettings::get_global(cx)
                        .global_lsp_settings
                        .get_request_timeout(),
                )
            });
            let uri = lsp::Uri::from_file_path(absolute.ok_or(DENIED)?).map_err(|_| DENIED)?;
            let response = server
                .request::<lsp::request::Rename>(
                    lsp::RenameParams {
                        text_document_position: lsp::TextDocumentPositionParams {
                            text_document: lsp::TextDocumentIdentifier { uri },
                            position: language::point_to_lsp(
                                resolved.position.to_point_utf16(&document.snapshot),
                            ),
                        },
                        new_name: input.new_name,
                        work_done_progress_params: Default::default(),
                    },
                    timeout,
                )
                .await
                .into_response()
                .map_err(|_| "Language server rename request failed.")?;
            request.review(response.unwrap_or_default(), cx).await
        })
    }
}
