use std::collections::VecDeque;
use std::fmt;
use std::path::{Component, Path};
use std::sync::Arc;

use gpui::{App, AsyncApp, Entity};
use language::{Buffer, Location};
use project::{
    CodeAction, DisableAiSettings, Project, ProjectPath, WorktreeSettings,
    lsp_store::OpenLspBufferHandle, trusted_worktrees::TrustedWorktrees,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use text::ToPoint as _;
use text::{Anchor, Point};

/// Identifies a specific symbol (declaration or usage) in the source code.
///
/// Use the file path, line number, and symbol name from file outlines, grep results, or other tool outputs to populate these fields.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SymbolLocator {
    /// The relative path of the file containing the symbol (e.g. "crates/editor/src/editor.rs").
    pub file_path: String,

    /// The 1-based line number where the symbol appears. Use the line numbers from file outlines or grep results.
    pub line: u32,

    /// The name of the symbol (function name, type name, variable name, etc.)
    pub symbol_name: String,
}

pub struct PendingCodeActions {
    pub actions: Vec<CodeAction>,
    pub list_id: String,
    pub(super) document: SemanticDocument,
}

pub type CodeActionStore = Entity<Option<PendingCodeActions>>;

pub struct ResolvedSymbol {
    pub(super) document: SemanticDocument,
    pub position: Anchor,
}

pub(super) const UNAVAILABLE: &str =
    "No language server is ready with this capability for this document.";
pub(super) const STALE: &str = "The document is stale. Read the current file and repeat the query.";
pub(super) const DENIED: &str =
    "The file is outside the trusted, visible project files available to the agent.";

pub(super) fn trusted_project(project: &Project, cx: &App) -> bool {
    !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

pub(super) fn visible_path(project: &Project, path: &ProjectPath, cx: &App) -> Option<String> {
    let tree = project.worktree_for_id(path.worktree_id, cx)?;
    let tree = tree.read(cx);
    let absolute = tree.absolutize(&path.path);
    if !tree.is_visible()
        || absolute.starts_with(paths::config_dir())
        || agent_skills::is_agents_skills_path(&absolute)
        || path.path.as_std_path().components().any(|part| {
            util::paths::component_matches_ignore_ascii_case(
                part.as_os_str(),
                paths::local_settings_folder_name(),
            )
        })
        || !trusted_project(project, cx)
        || !tree.entry_for_path(&path.path)?.is_file()
        || !crate::allowed_rule_path(project, tree, &path.path, false, cx)
        || DisableAiSettings::get(Some(path.into()), cx).disable_ai
        || [
            WorktreeSettings::get_global(cx),
            WorktreeSettings::get(Some(path.into()), cx),
        ]
        .iter()
        .any(|settings| {
            settings.is_path_private(&path.path) || settings.is_path_excluded(&path.path)
        })
    {
        return None;
    }
    let display = tree.root_name().join(&path.path).as_unix_str().to_owned();
    (!display.chars().any(char::is_control)).then_some(display)
}

pub(super) struct SemanticDocument {
    pub buffer: Entity<Buffer>,
    pub path: ProjectPath,
    pub snapshot: text::BufferSnapshot,
    disk_state: language::DiskState,
    _registration: OpenLspBufferHandle,
}

impl SemanticDocument {
    pub async fn open(
        project: &Entity<Project>,
        path: &str,
        cx: &mut AsyncApp,
    ) -> Result<Self, String> {
        if Path::new(path)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(DENIED.into());
        }
        let path = project
            .read_with(cx, |project, cx| project.find_project_path(path, cx))
            .ok_or(DENIED)?;
        Self::open_path(project, path, cx).await
    }

    pub async fn open_path(
        project: &Entity<Project>,
        path: ProjectPath,
        cx: &mut AsyncApp,
    ) -> Result<Self, String> {
        let buffer = project
            .update(cx, |project, cx| {
                visible_path(project, &path, cx).ok_or(DENIED)?;
                if let Some(trusted) = TrustedWorktrees::try_get_global(cx)
                    && !trusted.update(cx, |trusted, cx| {
                        trusted.can_trust(&project.worktree_store(), path.worktree_id, cx)
                    })
                {
                    return Err(DENIED);
                }
                Ok(project.open_buffer(path.clone(), cx))
            })?
            .await
            .map_err(|_| "Could not open the project file.")?;
        project.update(cx, |project, cx| {
            visible_path(project, &path, cx).ok_or(DENIED)?;
            let document = Self {
                path,
                snapshot: buffer.read(cx).text_snapshot(),
                disk_state: buffer.read(cx).file().ok_or(STALE)?.disk_state(),
                _registration: project.register_buffer_with_language_servers(&buffer, cx),
                buffer,
            };
            document.validate(project, cx)?;
            Ok(document)
        })
    }

    pub fn validate(&self, project: &Project, cx: &App) -> Result<String, String> {
        let current = self.buffer.read(cx);
        let file = current.file().ok_or(STALE)?;
        if current.version() != *self.snapshot.version()
            || current.line_ending() != self.snapshot.line_ending()
            || current.has_conflict()
            || !self.disk_state.exists()
            || file.disk_state() != self.disk_state
            || ProjectPath::from_file(file.as_ref(), cx) != self.path
        {
            return Err(STALE.into());
        }
        visible_path(project, &self.path, cx).ok_or_else(|| DENIED.to_string())
    }

    pub fn require_capability(
        &self,
        project: &Entity<Project>,
        supports: impl Fn(&lsp::ServerCapabilities) -> bool,
        cx: &AsyncApp,
    ) -> Result<(), String> {
        // Remote Project requests perform the document capability check on the host.
        if project.read_with(cx, |project, _| project.is_local()) {
            self.server(project, supports, cx)?;
        }
        Ok(())
    }

    pub fn server(
        &self,
        project: &Entity<Project>,
        supports: impl Fn(&lsp::ServerCapabilities) -> bool,
        cx: &AsyncApp,
    ) -> Result<Arc<lsp::LanguageServer>, String> {
        project.read_with(cx, |project, cx| {
            self.validate(project, cx)?;
            let store = project.lsp_store();
            let store = store.read(cx);
            store
                .relevant_server_ids_for_capability_check(&self.buffer, cx)
                .into_iter()
                .filter_map(|id| store.language_server_for_id(id))
                .find(|server| supports(&server.capabilities()))
                .ok_or_else(|| UNAVAILABLE.to_string())
        })
    }
}

pub const MAX_LINE_DISPLAY_LEN: usize = 200;

pub(super) fn safe_label(value: &str) -> String {
    if value.contains(['/', '\\']) || value.chars().any(char::is_control) {
        return "Details available in the editor".into();
    }
    value.chars().take(MAX_LINE_DISPLAY_LEN).collect()
}

pub struct LocationDisplay {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub snippet: String,
    pub truncated: bool,
}

impl LocationDisplay {
    pub(super) fn render_locations<'a>(
        locations: impl ExactSizeIterator<Item = &'a Location>,
        description: &str,
        symbol: &str,
        project: &Project,
        cx: &App,
    ) -> String {
        let total = locations.len();
        if total == 0 {
            return format!("No {description} found for '{symbol}'.");
        }
        let displays = locations
            .filter_map(|location| Self::from_location(location, project, cx))
            .take(100)
            .collect::<Vec<_>>();
        let mut output = format!(
            "Showing {} {description} location(s) for `{symbol}`:\n",
            displays.len()
        );
        if displays.len() < total {
            output.push_str("Some locations were omitted due to access or result limits.\n");
        }
        for display in displays {
            output.push_str(&format!("\n## {display}\n"));
        }
        output
    }

    fn from_location(location: &Location, project: &Project, cx: &App) -> Option<Self> {
        let buffer = location.buffer.read(cx);
        let file = buffer.file()?;
        let path = visible_path(project, &ProjectPath::from_file(file.as_ref(), cx), cx)?;
        if file.disk_state().is_deleted() || buffer.has_conflict() {
            return None;
        }
        let snapshot = buffer.snapshot();
        let range =
            location.range.start.to_point(&snapshot)..location.range.end.to_point(&snapshot);
        let start_line = range.start.row + 1;
        let end_line = range.end.row + 1;

        let line_len = snapshot.line_len(range.start.row);
        let truncated = line_len as usize > MAX_LINE_DISPLAY_LEN;
        let snippet: String = snapshot
            .text_for_range(Point::new(range.start.row, 0)..Point::new(range.start.row, line_len))
            .flat_map(|chunk| chunk.chars())
            .skip_while(|c| c.is_whitespace())
            .take(MAX_LINE_DISPLAY_LEN)
            .collect::<String>();
        let snippet = snippet.trim_end().to_string();

        Some(Self {
            path,
            start_line,
            end_line,
            snippet,
            truncated,
        })
    }
}

impl fmt::Display for LocationDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let truncated_label = if self.truncated { " (truncated)" } else { "" };
        if self.start_line == self.end_line {
            writeln!(f, "{}#L{}{truncated_label}", self.path, self.start_line)?;
        } else {
            writeln!(
                f,
                "{}#L{}-{}{truncated_label}",
                self.path, self.start_line, self.end_line
            )?;
        }
        writeln!(f, "```")?;
        writeln!(f, "{}", self.snippet)?;
        write!(f, "```")
    }
}

/// Searches for `needle` in a char iterator, returning the byte offset of the
/// first occurrence without collecting the full iterator into a string.
///
/// Equivalent to [`str::find`]
fn find_in_char_iter(chars: impl Iterator<Item = char>, needle: &str) -> Option<usize> {
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.is_empty() {
        return Some(0);
    }

    let mut window: VecDeque<char> = VecDeque::with_capacity(needle_chars.len());
    let mut byte_offsets: VecDeque<usize> = VecDeque::with_capacity(needle_chars.len());
    let mut byte_offset = 0usize;

    for ch in chars {
        window.push_back(ch);
        byte_offsets.push_back(byte_offset);
        byte_offset += ch.len_utf8();

        if window.len() > needle_chars.len() {
            window.pop_front();
            byte_offsets.pop_front();
        }

        if window.len() == needle_chars.len()
            && window.iter().zip(needle_chars.iter()).all(|(a, b)| a == b)
        {
            return byte_offsets.front().copied();
        }
    }

    None
}

impl SymbolLocator {
    /// Resolves this locator into a concrete buffer and position.
    ///
    /// Opens the file at `file_path`, then searches for `symbol_name` on the
    /// specified `line`. Returns an error if the file can't be found, the line
    /// is out of range, or the symbol name doesn't appear on that line.
    /// If the symbol name appears multiple times on the line, uses the first
    /// occurrence.
    pub async fn resolve(
        &self,
        project: &Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<ResolvedSymbol, String> {
        let Self {
            file_path,
            line,
            symbol_name,
        } = self;

        if *line == 0 || symbol_name.trim().is_empty() || symbol_name.chars().any(char::is_control)
        {
            return Err("Provide a non-empty symbol and a 1-based line number.".into());
        }
        let document = SemanticDocument::open(project, file_path, cx).await?;
        let snapshot = &document.snapshot;
        let row = *line - 1;
        if row > snapshot.max_point().row {
            return Err(STALE.into());
        }
        let line_len = snapshot.line_len(row);
        let line_start = Point::new(row, 0);
        let line_end = Point::new(row, line_len);
        let line_chars = || {
            snapshot
                .text_for_range(line_start..line_end)
                .flat_map(|chunk| chunk.chars())
        };

        let byte_offset = find_in_char_iter(line_chars(), symbol_name)
            .ok_or("Symbol not found on this line. Read the current file and retry.")?;
        let position = snapshot.anchor_before(Point::new(row, byte_offset as u32));
        Ok(ResolvedSymbol { document, position })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentTool, ApplyCodeActionTool, ApplyCodeActionToolInput, ContextServerRegistry,
        FindReferencesTool, FindReferencesToolInput, GetCodeActionsTool, GetCodeActionsToolInput,
        GoToDefinitionTool, GoToDefinitionToolInput, RenameTool, RenameToolInput, Templates,
        Thread, ToolCallEventStream, ToolInput,
    };
    use agent_client_protocol::v2::schema as acp;
    use agent_settings::AgentSettings;
    use futures::StreamExt as _;
    use gpui::{AppContext as _, TestAppContext, UpdateGlobal, proptest::prelude::*};
    use project::FakeFs;
    use serde_json::json;
    use std::sync::Arc;
    use util::path;

    #[gpui::test]
    async fn missing_server_is_distinct_from_no_results(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.txt": "value"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        cx.run_until_parked();
        for path in [None, Some("test/main.txt".to_string())] {
            let result = cx
                .update(|cx| {
                    Arc::new(crate::DiagnosticsTool::new(project.clone())).run(
                        ToolInput::resolved(crate::DiagnosticsToolInput { path }),
                        ToolCallEventStream::test().0,
                        cx,
                    )
                })
                .await;
            assert_eq!(result.expect_err("missing diagnostic service"), UNAVAILABLE);
        }
        let tool = Arc::new(GoToDefinitionTool::new(project));
        let result = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(GoToDefinitionToolInput {
                        symbol: SymbolLocator {
                            file_path: "test/main.txt".into(),
                            line: 1,
                            symbol_name: "value".into(),
                        },
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(result.expect_err("no server").contains("language server"));
    }

    #[gpui::test]
    async fn symbol_errors_and_locations_exclude_private_and_external_files(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"private.txt": "hidden-marker"}))
            .await;
        fs.insert_tree(path!("/outside"), json!({"other.txt": "external-marker"}))
            .await;
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.private_files =
                        Some(vec!["**/private.txt".to_string()].into());
                });
            });
        });
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        cx.run_until_parked();
        for path in [path!("/test/private.txt"), path!("/outside/other.txt")] {
            let buffer = project
                .update(cx, |project, cx| project.open_local_buffer(path, cx))
                .await
                .expect("simulate a language server target");
            project.read_with(cx, |project, cx| {
                let start = buffer.read(cx).anchor_before(0);
                let location = Location {
                    buffer,
                    range: start..start,
                };
                assert!(LocationDisplay::from_location(&location, project, cx).is_none());
            });
        }
        let symbol = SymbolLocator {
            file_path: "test/private.txt".into(),
            line: 1,
            symbol_name: "absent".into(),
        };
        let result = cx
            .update(|cx| cx.spawn(async move |cx| symbol.resolve(&project, cx).await))
            .await;
        assert!(matches!(result, Err(message) if message == DENIED));
    }

    struct SemanticTest {
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        thread: Entity<Thread>,
        symbol: SymbolLocator,
        _handle: OpenLspBufferHandle,
        server: lsp::FakeLanguageServer,
    }

    fn replacement(uri: lsp::Uri, new_text: String) -> lsp::WorkspaceEdit {
        let edit = lsp::TextEdit {
            range: lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 8)),
            new_text,
        };
        lsp::WorkspaceEdit {
            changes: Some([(uri, vec![edit])].into_iter().collect()),
            ..Default::default()
        }
    }

    async fn setup(cx: &mut TestAppContext) -> SemanticTest {
        let fake = crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": "fn first() {}"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            language::FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    definition_provider: Some(lsp::OneOf::Left(true)),
                    references_provider: Some(lsp::OneOf::Left(true)),
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    ..Default::default()
                },
                initializer: Some(Box::new(|server| {
                    server.set_request_handler::<lsp::request::GotoDefinition, _, _>(
                        |_, _| async { Ok(None) },
                    );
                    server.set_request_handler::<lsp::request::References, _, _>(
                        |params, _| async move {
                            Ok(Some(vec![lsp::Location {
                                uri: params.text_document_position.text_document.uri,
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 3),
                                    lsp::Position::new(0, 8),
                                ),
                            }]))
                        },
                    );
                    server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
                        |params, _| async move {
                            let action = lsp::CodeAction {
                                title: "Change function name".into(),
                                edit: Some(replacement(params.text_document.uri, "updated".into())),
                                ..Default::default()
                            };
                            Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(action)]))
                        },
                    );
                    server.set_request_handler::<lsp::request::Rename, _, _>(
                        |params, _| async move {
                            let uri = params.text_document_position.text_document.uri;
                            Ok(Some(replacement(uri, params.new_name)))
                        },
                    );
                })),
                ..Default::default()
            },
        );
        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/test/main.rs"), cx)
            })
            .await
            .expect("open source");
        let server = servers.next().await.expect("running server");
        cx.run_until_parked();
        let symbol = SymbolLocator {
            file_path: "test/main.rs".into(),
            line: 1,
            symbol_name: "first".into(),
        };
        let context = cx.new(|_| prompt_store::ProjectContext::default());
        let store = project.read_with(cx, |project, _| project.context_server_store());
        let registry = cx.new(|cx| ContextServerRegistry::new(store, cx));
        let thread = cx.new(|cx| {
            Thread::new(
                project.clone(),
                context,
                registry,
                Templates::new(),
                Some(fake.model("fake")),
                cx,
            )
        });

        SemanticTest {
            project,
            buffer,
            thread,
            symbol,
            _handle,
            server,
        }
    }

    #[gpui::test]
    async fn definitions_and_references_distinguish_empty_and_visible_matches(
        cx: &mut TestAppContext,
    ) {
        let test = setup(cx).await;
        let project = &test.project;
        let symbol = &test.symbol;
        let lsp = project.read_with(cx, |project, _| project.lsp_store());
        let server_id = test.server.server.server_id();
        lsp.read_with(cx, |store, cx| {
            assert!(store.is_current_document_version(test.buffer.read(cx), server_id, 0));
            assert!(!store.is_current_document_version(test.buffer.read(cx), server_id, 1));
        });
        let no_result = cx
            .update(|cx| {
                Arc::new(GoToDefinitionTool::new(project.clone())).run(
                    ToolInput::resolved(GoToDefinitionToolInput {
                        symbol: symbol.clone(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .expect("server returned no matches");
        assert!(no_result.contains("No definition found"));

        let references = cx
            .update(|cx| {
                Arc::new(FindReferencesTool::new(project.clone())).run(
                    ToolInput::resolved(FindReferencesToolInput {
                        symbol: symbol.clone(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .expect("references");
        assert!(references.contains("test/main.rs#L1"), "{references}");
    }

    #[gpui::test]
    async fn code_action_lists_are_bound_to_one_call(cx: &mut TestAppContext) {
        let test = setup(cx).await;
        let project = &test.project;
        let symbol = &test.symbol;
        let thread = &test.thread;
        let actions: CodeActionStore = cx.new(|_| None);
        let get = Arc::new(GetCodeActionsTool::new(project.clone(), actions.clone()));
        let apply = Arc::new(ApplyCodeActionTool::new(
            project.clone(),
            actions.clone(),
            thread.downgrade(),
        ));
        let output = cx
            .update(|cx| {
                get.run(
                    ToolInput::resolved(GetCodeActionsToolInput {
                        symbol: symbol.clone(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .expect("actions");
        let list_id = actions.read_with(cx, |actions, _| {
            actions.as_ref().expect("pending action").list_id.clone()
        });
        assert!(output.contains(&list_id));
        assert!(output.contains("Change function name"));
        let apply_once = |id: String, cx: &mut TestAppContext| {
            let (stream, events) = ToolCallEventStream::test();
            let task = cx.update(|cx| {
                apply.clone().run(
                    ToolInput::resolved(ApplyCodeActionToolInput {
                        list_id: id,
                        index: 1,
                    }),
                    stream,
                    cx,
                )
            });
            (task, events)
        };
        let (wrong_list, _) = apply_once("obsolete".into(), cx);
        assert!(
            wrong_list
                .await
                .expect_err("wrong list")
                .contains("No matching")
        );
        let (action, mut events) = apply_once(list_id.clone(), cx);
        let approval = events.expect_authorization().await;
        assert!(
            approval
                .response
                .send(acp_thread::SelectedPermissionOutcome::new(
                    acp::PermissionOptionId::new("cancel"),
                    acp::PermissionOptionKind::RejectOnce
                ))
                .is_ok()
        );
        assert!(
            action
                .await
                .expect_err("declined action")
                .contains("Permission denied")
        );
        let (replay, _) = apply_once(list_id, cx);
        assert!(
            replay
                .await
                .expect_err("already consumed")
                .contains("No matching")
        );
    }

    #[gpui::test]
    async fn rename_requires_fresh_explicit_approval(cx: &mut TestAppContext) {
        let test = setup(cx).await;
        let project = test.project.clone();
        let symbol = &test.symbol;
        let thread = &test.thread;
        let buffer = &test.buffer;
        let tool = Arc::new(RenameTool::new(project, thread.downgrade()));
        let run = |cx: &mut TestAppContext| {
            let (stream, events) = ToolCallEventStream::test();
            let task = cx.update(|cx| {
                tool.clone().run(
                    ToolInput::resolved(RenameToolInput {
                        symbol: symbol.clone(),
                        new_name: "second".into(),
                    }),
                    stream,
                    cx,
                )
            });
            (task, events)
        };
        let set_permission = |mode, cx: &mut TestAppContext| {
            cx.update(|cx| {
                let mut settings = AgentSettings::get_global(cx).clone();
                settings.tool_permissions.default = mode;
                AgentSettings::override_global(settings, cx);
            });
        };
        set_permission(settings::ToolPermissionMode::Deny, cx);
        let (denied, _) = run(cx);
        assert!(
            denied
                .await
                .expect_err("blocked")
                .contains("Permission denied")
        );

        set_permission(settings::ToolPermissionMode::Allow, cx);
        for action in ["cancel", "revoke", "stale", "apply"] {
            let (task, mut events) = run(cx);
            let auth = events.expect_authorization().await;
            let acp_thread::PermissionOptions::Flat(options) = auth.options else {
                panic!("expected one-time prompt");
            };
            assert_eq!(options.len(), 2);
            assert_eq!(
                buffer.read_with(cx, |buffer, _| buffer.text().trim().to_owned()),
                "fn first() {}"
            );
            if action == "revoke" {
                set_permission(settings::ToolPermissionMode::Deny, cx);
            }
            if action == "stale" {
                buffer.update(cx, |buffer, cx| buffer.append(" ", cx));
            }
            let (id, kind) = if action == "cancel" {
                ("cancel", acp::PermissionOptionKind::RejectOnce)
            } else {
                ("apply", acp::PermissionOptionKind::AllowOnce)
            };
            assert!(
                auth.response
                    .send(acp_thread::SelectedPermissionOutcome::new(
                        acp::PermissionOptionId::new(id),
                        kind
                    ))
                    .is_ok()
            );
            let result = task.await;
            match action {
                "cancel" | "revoke" => {
                    assert!(result.expect_err("cancelled").contains("Permission denied"));
                    set_permission(settings::ToolPermissionMode::Allow, cx);
                }
                "stale" => assert_eq!(result.expect_err("stale"), STALE),
                _ => {
                    result.expect("approved");
                    let diff = events.expect_diff().await;
                    assert!(
                        diff.read_with(cx, |diff, _| matches!(
                            diff,
                            acp_thread::Diff::Finalized(_)
                        ))
                    );
                }
            }
        }
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "fn second() {} "
        );
    }

    #[gpui::property_test]
    fn find_in_char_iter_test(
        // limited character sets to increase odds of finding matches
        #[strategy = "[abcd]{100,1000}"] haystack: String,
        #[strategy = "[abcd]{1,5}"] needle: String,
    ) -> Result<(), TestCaseError> {
        let expected = haystack.find(&needle);
        let actual = find_in_char_iter(haystack.chars(), &needle);
        prop_assert_eq!(actual, expected);
        Ok::<_, TestCaseError>(())
    }
}
