use std::sync::Arc;

use super::symbol_locator::{LocationDisplay, SymbolLocator, UNAVAILABLE};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Finds all references to a symbol across the project using the language server.
///
/// Returns a list of locations where the symbol is referenced, including file paths, line numbers, and code snippets for each reference.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct FindReferencesToolInput {
    /// The symbol to find references of.
    pub symbol: SymbolLocator,
}

pub struct FindReferencesTool {
    project: Entity<Project>,
}

impl FindReferencesTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for FindReferencesTool {
    type Input = FindReferencesToolInput;
    type Output = String;

    const NAME: &'static str = "find_references";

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
        let title = ui::t("Find references");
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
                        capabilities.references_provider,
                        None | Some(lsp::OneOf::Left(false))
                    )
                },
                cx,
            )?;
            let references = project
                .update(cx, |project, cx| {
                    project.references(&document.buffer, resolved.position, cx)
                })
                .await
                .map_err(|_| "Language server query failed.")?
                .ok_or(UNAVAILABLE)?;
            project.read_with(cx, |project, cx| {
                document.validate(project, cx)?;
                Ok(LocationDisplay::render_locations(
                    references.iter(),
                    "reference",
                    &input.symbol.symbol_name,
                    project,
                    cx,
                ))
            })
        })
    }
}
