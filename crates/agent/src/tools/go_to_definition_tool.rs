use std::sync::Arc;

use super::symbol_locator::{LocationDisplay, SymbolLocator, UNAVAILABLE};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Jumps to the definition of a symbol using the language server.
///
/// Returns the file path and line number of the symbol's definition, along with a snippet of the source code at that location.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number of a usage you want to navigate from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoToDefinitionToolInput {
    /// The symbol to find the definition of.
    pub symbol: SymbolLocator,
}

pub struct GoToDefinitionTool {
    project: Entity<Project>,
}

impl GoToDefinitionTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for GoToDefinitionTool {
    type Input = GoToDefinitionToolInput;
    type Output = String;

    const NAME: &'static str = "go_to_definition";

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
        let title = ui::t("Go to Definition");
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
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive tool input: {e}"))?;

            let resolved = input.symbol.resolve(&project, cx).await?;
            let document = &resolved.document;
            document.require_capability(
                &project,
                |capabilities| {
                    !matches!(
                        capabilities.definition_provider,
                        None | Some(lsp::OneOf::Left(false))
                    )
                },
                cx,
            )?;
            let definitions = project
                .update(cx, |project, cx| {
                    project.definitions(&document.buffer, resolved.position, cx)
                })
                .await
                .map_err(|_| "Language server query failed.")?
                .ok_or(UNAVAILABLE)?;
            project.read_with(cx, |project, cx| {
                document.validate(project, cx)?;
                Ok(LocationDisplay::render_locations(
                    definitions.iter().map(|link| &link.target),
                    "definition",
                    &input.symbol.symbol_name,
                    project,
                    cx,
                ))
            })
        })
    }
}
