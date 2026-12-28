use super::*;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::marker::PhantomData;
use text::ToPointUtf16 as _;

use super::super::{MAX_OUTPUT, MAX_SHARE, blocked};

// lsp::Edit is an untagged union with Plain first. Accepting its permissive
// representation here would erase annotationId before approval can reject it.
pub(super) struct Wire<R>(PhantomData<R>);
impl<R: request::Request> request::Request for Wire<R> {
    type Params = R::Params;
    type Result = Value;
    const METHOD: &'static str = R::METHOD;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WorkspaceEdit {
    changes: Option<BTreeMap<String, Vec<Edit>>>,
    document_changes: Option<Vec<DocumentChange>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DocumentChange {
    text_document: Target,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    uri: String,
    version: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Edit {
    range: lsp::Range,
    new_text: String,
}

struct Proposal {
    id: String,
    action: lsp::CodeAction,
    changes: Option<Vec<DocumentChange>>,
}

fn changes(raw: &Value) -> Result<Vec<DocumentChange>> {
    let edit = WorkspaceEdit::deserialize(raw).map_err(|_| anyhow!("restricted"))?;
    let files = match (edit.changes, edit.document_changes) {
        (None, Some(files)) => files,
        (Some(map), None) => map
            .into_iter()
            .map(|(uri, edits)| DocumentChange {
                text_document: Target { uri, version: None },
                edits,
            })
            .collect(),
        _ => bail!("restricted"),
    };
    ensure!(!files.is_empty() && files.len() <= 16, "invalid_edit");
    Ok(files)
}

fn target_uri(raw: &str) -> Result<lsp::Uri> {
    let path = raw.strip_prefix("file:/").context("restricted")?;
    let lower = path.to_ascii_lowercase();
    ensure!(
        !path.contains('\\')
            && !path.starts_with("///")
            && !path
                .split('/')
                .any(|component| matches!(component, "." | ".."))
            && !raw.chars().any(char::is_control)
            && !["%2f", "%5c", "%2e", "%00"]
                .iter()
                .any(|part| lower.contains(part)),
        "restricted"
    );
    let uri: lsp::Uri = raw.parse().map_err(|_| anyhow!("restricted"))?;
    ensure!(
        uri.host().is_none() && uri.fragment().is_none() && uri.query().is_none(),
        "restricted"
    );
    if path.ends_with(".java") {
        ensure!(
            project::java_project::parse_java_uri(raw).is_some(),
            "restricted"
        );
    }
    Ok(uri)
}

impl Service<'_> {
    pub(super) async fn rename(&self, new_name: String, cx: &mut AsyncApp) -> Result<Semantic> {
        ensure!(
            new_name.len() <= 256
                && !blocked(&new_name)
                && new_name
                    .starts_with(|character: char| character.is_alphabetic()
                        || matches!(character, '_' | '$'))
                && new_name
                    .chars()
                    .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$')),
            "invalid_arguments"
        );
        // Project::perform_rename and Project::format would apply the response.
        let raw = self
            .request::<Wire<request::Rename>>(
                lsp::RenameParams {
                    text_document_position: self.position(),
                    new_name,
                    work_done_progress_params: Default::default(),
                },
                cx,
            )
            .await?;
        ensure!(!raw.is_null(), "no_edits");
        self.plan(changes(&raw)?, cx).await
    }

    pub(super) async fn format(&self, cx: &mut AsyncApp) -> Result<Semantic> {
        let selection = self.selection;
        let options = selection.buffer.read_with(cx, |buffer, cx| {
            let snapshot = buffer.snapshot();
            let position = language::point_from_lsp(selection.range.start).0;
            project::lsp_command::lsp_formatting_options(&snapshot.settings_at(position, cx))
        });
        let text_document = selection.document.clone();
        let selected = selection.range.start != selection.range.end;
        let raw = if selected {
            self.request::<Wire<request::RangeFormatting>>(
                lsp::DocumentRangeFormattingParams {
                    text_document,
                    options,
                    range: selection.range,
                    work_done_progress_params: Default::default(),
                },
                cx,
            )
            .await?
        } else {
            self.request::<Wire<request::Formatting>>(
                lsp::DocumentFormattingParams {
                    text_document,
                    options,
                    work_done_progress_params: Default::default(),
                },
                cx,
            )
            .await?
        };
        ensure!(!raw.is_null(), "no_edits");
        let edits = Vec::<Edit>::deserialize(&raw).map_err(|_| anyhow!("restricted"))?;
        if selected {
            ensure!(
                edits
                    .iter()
                    .all(|edit| selection.range.start <= edit.range.start
                        && edit.range.end <= selection.range.end),
                "restricted"
            );
        }
        self.plan(
            vec![DocumentChange {
                text_document: Target {
                    uri: selection.document.uri.to_string(),
                    version: Some(self.proof.version),
                },
                edits,
            }],
            cx,
        )
        .await
    }

    fn context(&self, cx: &AsyncApp) -> Result<lsp::CodeActionContext> {
        let selection = self.selection;
        selection.project.read_with(cx, |project, cx| {
            let snapshot = selection.buffer.read(cx).snapshot();
            let range = byte_range(&snapshot, selection.range)?;
            let store = project.lsp_store();
            let store = store.read(cx);
            let mut diagnostics = Vec::new();
            let uri = &selection.document.uri;
            for (server, entry) in snapshot.diagnostic_entries_in_range_with_server_id(range, false)
            {
                if server != self.proof.server.server_id() || !entry.diagnostic.is_primary {
                    continue;
                }
                let entry = entry.clone().map_coordinates(|range| {
                    range.start.to_point_utf16(&snapshot)..range.end.to_point_utf16(&snapshot)
                });
                let diagnostic = if self.proof.server.name().0.as_ref() == "jdtls" {
                    let range =
                        language::range_to_lsp(entry.range).map_err(|_| anyhow!("stale"))?;
                    store
                        .java_inspection_lsp_diagnostic(
                            &selection.path,
                            server,
                            range,
                            entry.diagnostic.code.as_ref(),
                            uri,
                            cx,
                        )
                        .map_err(|_| anyhow!("stale"))?
                } else {
                    entry
                        .to_lsp_diagnostic_stub(uri)
                        .map_err(|_| anyhow!("stale"))?
                };
                diagnostics.push(diagnostic);
            }
            Ok(lsp::CodeActionContext {
                diagnostics,
                trigger_kind: Some(lsp::CodeActionTriggerKind::INVOKED),
                ..Default::default()
            })
        })
    }

    fn proposal(&self, raw: &Value, cx: &AsyncApp) -> Result<Proposal> {
        ensure!(
            raw["command"].is_null() && raw["disabled"].is_null(),
            "restricted"
        );
        let action = lsp::CodeAction::deserialize(raw).map_err(|_| anyhow!("restricted"))?;
        ensure!(
            safe_label(&action.title) && action.command.is_none() && action.disabled.is_none(),
            "restricted"
        );
        let changes = if !raw["edit"].is_null() {
            let changes = changes(&raw["edit"])?;
            self.targets(&changes, cx)?;
            Some(changes)
        } else {
            ensure!(
                action.data.is_some()
                    && self.supports(request::CodeActionResolveRequest::METHOD, cx),
                "unsupported"
            );
            None
        };
        let mut canonical = raw.clone();
        canonical.sort_all_objects();
        let mut hash = Sha256::new();
        hash.update(self.selection.buffer.entity_id().as_u64().to_le_bytes());
        hash.update(self.proof.server.server_id().0.to_le_bytes());
        hash.update(self.proof.version.to_le_bytes());
        if let Some(version) = self.proof.java_version {
            hash.update(serde_json::to_vec(&version)?);
        }
        hash.update(json!(self.selection.range).to_string());
        hash.update(canonical.to_string());
        Ok(Proposal {
            id: format!("{:x}", hash.finalize()),
            action,
            changes,
        })
    }

    pub(super) async fn actions(
        &self,
        selected: Option<&str>,
        cx: &mut AsyncApp,
    ) -> Result<Semantic> {
        let raw = self
            .request::<Wire<request::CodeActionRequest>>(
                lsp::CodeActionParams {
                    text_document: self.selection.document.clone(),
                    range: self.selection.range,
                    context: self.context(cx)?,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                cx,
            )
            .await?;
        let items = if raw.is_null() {
            &[][..]
        } else {
            raw.as_array().context("failed")?.as_slice()
        };
        let mut actions = Vec::new();
        let mut truncated = false;
        let mut filtered = false;
        for item in items {
            let Ok(proposal) = self.proposal(item, cx) else {
                filtered = true;
                continue;
            };
            if actions.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
            actions.push(proposal);
        }
        if let Some(id) = selected {
            let mut matches = actions.into_iter().filter(|proposal| proposal.id == id);
            let proposal = matches.next().context("no_matching_action")?;
            ensure!(matches.next().is_none(), "ambiguous");
            let changes = if let Some(changes) = proposal.changes {
                changes
            } else {
                let title = proposal.action.title.clone();
                let kind = proposal.action.kind.clone();
                let raw = self
                    .request::<Wire<request::CodeActionResolveRequest>>(proposal.action, cx)
                    .await?;
                let resolved = self.proposal(&raw, cx)?;
                ensure!(
                    resolved.action.title == title && resolved.action.kind == kind,
                    "stale"
                );
                resolved.changes.context("restricted")?
            };
            return self.plan(changes, cx).await;
        }
        let actions = actions
            .into_iter()
            .map(|proposal| json!({"id":proposal.id, "title":proposal.action.title}))
            .collect::<Vec<_>>();
        let status = if !actions.is_empty() {
            "ok"
        } else if filtered {
            "restricted"
        } else {
            "no_match"
        };
        Ok(Semantic {
            data: json!({"status":status,"actions":actions,"truncated":truncated}),
            ..Default::default()
        })
    }

    fn validate_version(&self, buffer: &Buffer, version: Option<i32>, cx: &App) -> Result<()> {
        let store = self.selection.project.read(cx).lsp_store();
        let store = store.read(cx);
        let current = store.current_document_version(buffer, self.proof.server.server_id());
        if let Some(expected) = version {
            ensure!(current == Some(expected), "stale");
        } else if buffer.is_dirty() {
            ensure!(current.is_some(), "stale");
        }
        Ok(())
    }

    fn targets(&self, changes: &[DocumentChange], cx: &AsyncApp) -> Result<Vec<ProjectPath>> {
        self.selection.project.read_with(cx, |project, cx| {
            let mut paths = Vec::new();
            for change in changes {
                let target = &change.text_document;
                let path = self.selection.target(&target_uri(&target.uri)?, true, cx)?;
                ensure!(
                    !paths.contains(&path) && change.edits.len() <= 128,
                    "invalid_edit"
                );
                if let Some(handle) = project.get_open_buffer(&path, cx) {
                    self.selection.validate(&path, &handle, true, cx)?;
                    self.validate_version(handle.read(cx), target.version, cx)?;
                } else {
                    ensure!(
                        target.version.is_none() && !self.selection.opened.contains_key(&path),
                        "stale"
                    );
                }
                ensure!(
                    change
                        .edits
                        .iter()
                        .all(|edit| edit.new_text.len() <= MAX_SHARE && !blocked(&edit.new_text)),
                    "restricted"
                );
                paths.push(path);
            }
            Ok(paths)
        })
    }

    async fn plan(&self, changes: Vec<DocumentChange>, cx: &mut AsyncApp) -> Result<Semantic> {
        let paths = self.targets(&changes, cx)?;
        let mut buffers = Vec::new();
        for path in &paths {
            self.check(cx)?;
            buffers.push(self.selection.open(path, true, cx).await?);
        }
        self.check(cx)?;
        self.selection.project.read_with(cx, |_, cx| {
            let mut result = Semantic::default();
            let mut remaining = MAX_OUTPUT;
            for ((path, change), buffer) in paths.iter().zip(changes).zip(buffers) {
                self.selection.validate(path, &buffer, true, cx)?;
                self.validate_version(buffer.read(cx), change.text_document.version, cx)?;
                let snapshot = buffer.read(cx).text_snapshot();
                let edits = preview(&snapshot, change.edits, &mut remaining)?;
                if !edits.is_empty() {
                    result
                        .edits
                        .push((buffer, snapshot.version().clone(), edits));
                }
            }
            ensure!(!result.edits.is_empty(), "no_edits");
            Ok(result)
        })
    }
}

fn preview(
    snapshot: &text::BufferSnapshot,
    edits: Vec<Edit>,
    remaining: &mut usize,
) -> Result<TextEdits> {
    let mut output = Vec::new();
    for edit in edits {
        let range = byte_range(snapshot, edit.range)?;
        let replacement = edit.new_text.replace("\r\n", "\n");
        ensure!(
            range.len() <= MAX_SHARE && replacement.len() <= MAX_SHARE,
            "too_large"
        );
        ensure!(
            !sensitive_context(snapshot, &range)
                && !blocked(&replacement)
                && !replacement.contains('\r'),
            "restricted"
        );
        let old = snapshot.text_for_range(range.clone()).collect::<String>();
        if old != replacement {
            *remaining = remaining
                .checked_sub(old.len() + replacement.len())
                .context("too_large")?;
            output.push((range, replacement));
        }
    }
    output.sort_by_key(|(range, _)| range.start);
    for ((previous, _), (next, _)) in output.iter().zip(output.iter().skip(1)) {
        ensure!(
            previous.end <= next.start && previous.start != next.start,
            "invalid_edit"
        );
    }
    Ok(output)
}
