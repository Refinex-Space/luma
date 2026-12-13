use super::symbol_locator::{DENIED, SemanticDocument, UNAVAILABLE, trusted_project, visible_path};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use futures::{Future, FutureExt as _};
use gpui::{App, Entity, Task};
use language::{DiagnosticSeverity, OffsetRangeExt};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{fmt::Write, sync::Arc};
use ui::SharedString;
use util::markdown::MarkdownInlineCode;

type Result<T, E = String> = core::result::Result<T, E>;

/// Get errors and warnings for the project or a specific file.
///
/// This tool can be invoked after a series of edits to determine if further edits are necessary, or if the user asks to fix errors or warnings in their codebase.
///
/// When a path is provided, shows all diagnostics for that specific file.
/// When no path is provided, shows a summary of error and warning counts for all files in the project.
///
/// This tool attempts to refresh diagnostics before returning.
/// If refreshing diagnostics fails (for example, if the language server does not support pull-based diagnostics), it will return any diagnostics already present.
/// Note that, in this case, the results may be out-of-date, and may or may not reflect the most recent edits.
/// If this happens, do not attempt to re-run this tool in the hope that refreshing will later succeed. Failures are typically persistent.
///
/// <example>
/// To get diagnostics for a specific file:
/// {
///     "path": "src/main.rs"
/// }
///
/// To get a project-wide diagnostic summary:
/// {}
/// </example>
///
/// <guidelines>
/// - If you think you can fix a diagnostic, make 1-2 attempts and then give up.
/// - Don't remove code you've generated just because you can't fix an error. The user can help you fix it.
/// </guidelines>
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsToolInput {
    /// The path to get diagnostics for. If not provided, returns a project-wide summary.
    ///
    /// This path should never be absolute, and the first component
    /// of the path should always be a root directory in a project.
    ///
    /// <example>
    /// If the project has the following root directories:
    ///
    /// - lorem
    /// - ipsum
    ///
    /// If you wanna access diagnostics for `dolor.txt` in `ipsum`, you should use the path `ipsum/dolor.txt`.
    /// </example>
    pub path: Option<String>,
}

pub struct DiagnosticsTool {
    project: Entity<Project>,
}

impl DiagnosticsTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

async fn with_cancellation<T>(f: impl Future<Output = T>, s: &ToolCallEventStream) -> Result<T> {
    futures::select! {
        result = f.fuse() => Ok(result),
        _ = s.cancelled_by_user().fuse() => {
            Err("Diagnostics cancelled by user".to_string())
        }
    }
}

fn diagnostic_output(
    has_server: bool,
    refreshed: bool,
    output: String,
    empty: &str,
) -> Result<String> {
    if !has_server && output.is_empty() {
        return Err(UNAVAILABLE.into());
    }
    let freshness = if !has_server {
        "No language server is ready. Cached diagnostics may be stale."
    } else if refreshed {
        "Requested fresh diagnostics from the language server."
    } else {
        "Showing cached diagnostics. Results may be stale."
    };
    let details = if output.is_empty() { empty } else { &output };
    Ok(format!("{freshness}\n\n{details}"))
}

fn diagnostic_message(message: &str) -> String {
    message
        .lines()
        .map(|line| {
            if line.contains(['/', '\\']) {
                "Path details omitted. See the editor diagnostic."
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl AgentTool for DiagnosticsTool {
    type Input = DiagnosticsToolInput;
    type Output = String;

    const NAME: &'static str = "diagnostics";

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Read
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Some(path) = input.ok().and_then(|input| match input.path {
            Some(path) if !path.is_empty() => Some(path),
            _ => None,
        }) {
            format!("{} · {}", ui::t("Diagnostics"), MarkdownInlineCode(&path)).into()
        } else {
            ui::t("Diagnostics").into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| e.to_string())?;

            if !project.read_with(cx, trusted_project) {
                return Err(DENIED.into());
            }
            let store = project.read_with(cx, |project, _| project.lsp_store());
            match input.path {
                Some(ref path) if !path.is_empty() => {
                    let open = SemanticDocument::open(&project, path, cx);
                    let document = with_cancellation(open, &event_stream).await??;
                    let can_pull = document
                        .server(
                            &project,
                            |capabilities| capabilities.diagnostic_provider.is_some(),
                            cx,
                        )
                        .is_ok();
                    let pull_task = store.update(cx, |store, cx| {
                        store.pull_diagnostics_for_buffer(document.buffer.clone(), cx)
                    });
                    let pulled = with_cancellation(pull_task, &event_stream).await?;
                    let has_server = project.read_with(cx, |project, cx| {
                        document.validate(project, cx)?;
                        Ok::<_, String>(
                            !store
                                .read(cx)
                                .relevant_server_ids_for_capability_check(&document.buffer, cx)
                                .is_empty(),
                        )
                    })?;
                    let snapshot = document.buffer.read_with(cx, |buffer, _| buffer.snapshot());
                    let mut output = String::new();
                    for (_, group) in snapshot.diagnostic_groups(None) {
                        let Some(entry) = group.entries.get(group.primary_ix) else {
                            continue;
                        };
                        let range = entry.range.to_point(&snapshot);
                        let severity = match entry.diagnostic.severity {
                            DiagnosticSeverity::ERROR => "error",
                            DiagnosticSeverity::WARNING => "warning",
                            _ => continue,
                        };
                        writeln!(
                            output,
                            "{} at line {}: {}",
                            severity,
                            range.start.row + 1,
                            diagnostic_message(entry.diagnostic.message.as_str())
                        )
                        .ok();
                    }
                    diagnostic_output(
                        has_server,
                        can_pull && pulled.is_ok(),
                        output,
                        "No reported errors or warnings for this file.",
                    )
                }
                _ => {
                    let task =
                        store.update(cx, |store, cx| store.pull_workspace_diagnostics_once(cx));
                    let succeeded = with_cancellation(task, &event_stream).await?;
                    project.read_with(cx, |project, cx| {
                        if !trusted_project(project, cx) {
                            return Err(DENIED.into());
                        }
                        let mut output = String::new();
                        for (path, _, summary) in project.diagnostic_summaries(true, cx) {
                            if summary.error_count == 0 && summary.warning_count == 0 {
                                continue;
                            }
                            let Some(display) = visible_path(project, &path, cx) else {
                                continue;
                            };
                            writeln!(
                                output,
                                "{}: {} error(s), {} warning(s)",
                                display, summary.error_count, summary.warning_count
                            )
                            .ok();
                        }
                        let mut has_server = false;
                        let mut can_pull = false;
                        for (id, _) in project.language_server_statuses(cx) {
                            if let Some(server) = store.read(cx).language_server_for_id(id) {
                                has_server = true;
                                can_pull |= server.capabilities().diagnostic_provider.is_some();
                            } else if !project.is_local() {
                                has_server = true;
                            }
                        }
                        diagnostic_output(
                            has_server,
                            succeeded && can_pull,
                            output,
                            "No reported errors or warnings in visible project files.",
                        )
                    })
                }
            }
        })
    }
}
