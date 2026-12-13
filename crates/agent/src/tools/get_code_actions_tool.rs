use std::sync::Arc;

use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::symbol_locator::{CodeActionStore, PendingCodeActions, SymbolLocator, UNAVAILABLE};
use crate::{AgentTool, ToolCallEventStream, ToolInput};

/// Gets the list of available code actions at a symbol location from the language server.
///
/// Code actions include quick fixes, refactorings, and other automated transformations suggested by the language server (e.g. "Add missing import", "Extract to function").
///
/// Use apply_code_action with the list ID and number to preview a text edit for user approval.
/// Actions requiring a command or file operation must be run manually in the editor.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetCodeActionsToolInput {
    /// The symbol to get code actions for.
    pub symbol: SymbolLocator,
}

pub struct GetCodeActionsTool {
    project: Entity<Project>,
    code_action_store: CodeActionStore,
}

impl GetCodeActionsTool {
    pub fn new(project: Entity<Project>, code_action_store: CodeActionStore) -> Self {
        Self {
            project,
            code_action_store,
        }
    }
}

impl AgentTool for GetCodeActionsTool {
    type Input = GetCodeActionsToolInput;
    type Output = String;

    const NAME: &'static str = "get_code_actions";

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        let title = ui::t("Code Actions");
        if let Ok(input) = input {
            format!(
                "{title} · {}",
                util::markdown::MarkdownInlineCode(&input.symbol.symbol_name)
            )
            .into()
        } else {
            title.into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let project = self.project.clone();
        let store = self.code_action_store.clone();
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive tool input: {e}"))?;

            store.update(cx, |store, _| *store = None);
            let resolved = input.symbol.resolve(&project, cx).await?;
            let document = resolved.document;
            document.require_capability(
                &project,
                |capabilities| {
                    !matches!(
                        capabilities.code_action_provider,
                        None | Some(lsp::CodeActionProviderCapability::Simple(false))
                    )
                },
                cx,
            )?;
            let mut actions = project
                .update(cx, |project, cx| {
                    let range = resolved.position..resolved.position;
                    project.code_actions(&document.buffer, range, None, cx)
                })
                .await
                .map_err(|_| "Language server code action query failed.")?
                .ok_or(UNAVAILABLE)?;
            project.read_with(cx, |project, cx| document.validate(project, cx))?;
            if actions.is_empty() {
                return Ok(format!(
                    "No code actions available for '{}' at this location.",
                    input.symbol.symbol_name
                ));
            }
            actions.truncate(50);
            let list_id = uuid::Uuid::new_v4().to_string();
            let mut output = format!("Code actions (list_id: {list_id}):\n");
            for (index, action) in actions.iter().enumerate() {
                let label = super::symbol_locator::safe_label(action.lsp_action.title());
                let manual = if action.lsp_action.command().is_some() {
                    " (editor only)"
                } else {
                    ""
                };
                output.push_str(&format!("{}. {label}{manual}\n", index + 1));
            }
            store.update(cx, |store, _| {
                *store = Some(PendingCodeActions {
                    actions,
                    document,
                    list_id,
                });
            });

            Ok(output)
        })
    }
}
