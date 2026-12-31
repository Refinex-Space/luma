use super::{DocumentDiagnostics, LanguageServerState, LocalLspStore, LspStore};
use crate::{ProjectPath, java_runtime::JDTLS};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use gpui::App;
use language::{Buffer, BufferSnapshot, Diagnostic, DiagnosticEntry, range_from_lsp};
use lsp::{DiagnosticTag, LanguageServerId, LanguageServerName, NumberOrString};
use std::{path::Path, sync::Arc};
use text::{PointUtf16, Unclipped};

const JAVA_SOURCE: &str = "Java";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImplicitUsage {
    Field,
    Method,
    Parameter,
}

pub(super) fn implicit_usage(
    adapter: Option<&LanguageServerName>,
    source: Option<&str>,
    code: Option<&NumberOrString>,
) -> Option<ImplicitUsage> {
    if adapter != Some(&JDTLS) || source != Some(JAVA_SOURCE) {
        return None;
    }
    // JDT LS sends Eclipse IProblem IDs as decimal strings. LSP also permits integers.
    let problem = match code? {
        NumberOrString::Number(code) => *code,
        NumberOrString::String(code) => code.parse().ok()?,
    };
    match problem {
        570425421 => Some(ImplicitUsage::Field),
        603979894 => Some(ImplicitUsage::Method),
        536870974 => Some(ImplicitUsage::Parameter),
        _ => None,
    }
}

type InspectionEntry = DiagnosticEntry<Unclipped<PointUtf16>>;
// Membership marks a genuine JDT report even when the server omitted tags.
// Editor fading is independent of the tags sent back to JDT for a fix.
pub(crate) type DiagnosticTags = HashMap<usize, Option<Vec<DiagnosticTag>>>;
pub(crate) type CodeActionTags = Vec<(LanguageServerId, Arc<DiagnosticTags>)>;

pub(crate) fn code_action_diagnostic(
    entry: &DiagnosticEntry<PointUtf16>,
    uri: &lsp::Uri,
    tags: Option<&DiagnosticTags>,
) -> Result<lsp::Diagnostic> {
    let mut diagnostic = entry.to_lsp_diagnostic_stub(uri)?;
    diagnostic.tags = tags
        .and_then(|tags| tags.get(&entry.diagnostic.group_id))
        .context("Java diagnostic is no longer current")?
        .clone();
    diagnostic.code_description = entry
        .diagnostic
        .code_description
        .clone()
        .map(|href| lsp::CodeDescription { href: Some(href) });
    Ok(diagnostic)
}

impl LocalLspStore {
    pub(super) fn is_running_jdt(&self, id: LanguageServerId) -> bool {
        matches!(
            self.language_servers.get(&id),
            Some(LanguageServerState::Running { adapter, server, .. })
                if adapter.name == JDTLS && server.server_id() == id
        )
    }

    pub(super) fn record_jdt_groups(
        &mut self,
        buffer: &Buffer,
        server_id: LanguageServerId,
        report: &mut DocumentDiagnostics,
        retained: &[InspectionEntry],
    ) {
        if !self.is_running_jdt(server_id) {
            return;
        }
        let Some(latest) = self
            .buffer_snapshots
            .get_mut(&buffer.remote_id())
            .and_then(|servers| servers.get_mut(&server_id))
            .and_then(|versions| versions.last_mut())
        else {
            return;
        };
        if latest.snapshot.version() != &buffer.version() {
            latest.commit_diagnostics = None;
            latest.jdt_tags = None;
            return;
        }
        // An unversioned publish is suitable for editor feedback but cannot certify
        // the staged file. Synthetic clears and merges carry no such proof either.
        latest.commit_diagnostics = (report.version == Some(latest.version) && retained.is_empty())
            .then(|| {
                report
                    .diagnostics
                    .iter()
                    .filter_map(|entry| {
                        let diagnostic = &entry.diagnostic;
                        if !diagnostic.is_primary {
                            return None;
                        }
                        let error = match diagnostic.severity {
                            lsp::DiagnosticSeverity::ERROR => true,
                            lsp::DiagnosticSeverity::WARNING => false,
                            _ => return None,
                        };
                        let start = entry.range.start.0.row;
                        let end = entry.range.end.0;
                        Some((
                            start,
                            end.row
                                .saturating_sub(u32::from(end.column == 0 && end.row > start)),
                            error,
                        ))
                    })
                    .collect()
            });
        // Without an LSP version we can only bind the notification to the
        // text at arrival. A synthetic merge cannot refresh retained groups.
        let mut groups = if report
            .version
            .is_none_or(|version| version == latest.version)
        {
            std::mem::take(&mut report.jdt_tags)
        } else {
            HashMap::default()
        };
        if let Some(previous) = latest.jdt_tags.take() {
            for entry in retained {
                let group = entry.diagnostic.group_id;
                if entry.diagnostic.is_primary
                    && let Some(tags) = previous.get(&group)
                {
                    groups.insert(group, tags.clone());
                }
            }
        }
        latest.jdt_tags = (!groups.is_empty()).then(|| Arc::new(groups));
    }

    fn java_entries<'a>(
        &'a self,
        path: &ProjectPath,
    ) -> impl Iterator<Item = (LanguageServerId, &'a InspectionEntry)> {
        let tree = path.worktree_id;
        self.diagnostics
            .get(&tree)
            .filter(|_| path.path.extension() == Some("java"))
            .and_then(|paths| paths.get(&path.path))
            .into_iter()
            .flatten()
            .filter(move |(id, _)| {
                self.is_running_jdt(*id)
                    && self.language_server_ids.iter().any(|(seed, instance)| {
                        seed.worktree_id == tree && seed.name == JDTLS && instance.id == *id
                    })
            })
            .flat_map(|(id, entries)| {
                entries.iter().filter_map(move |entry| {
                    let diagnostic = &entry.diagnostic;
                    (diagnostic.is_primary && diagnostic.source.as_deref() == Some(JAVA_SOURCE))
                        .then_some((*id, entry))
                })
            })
    }
}

impl LspStore {
    pub(crate) fn jdt_code_action_tags(&self, buffer: &Buffer) -> CodeActionTags {
        self.as_local()
            .and_then(|local| local.buffer_snapshots.get(&buffer.remote_id()))
            .into_iter()
            .flatten()
            .filter_map(|(id, versions)| {
                let latest = versions.last()?;
                let groups = latest.jdt_tags.as_ref()?;
                (latest.snapshot.version() == &buffer.version()).then(|| (*id, groups.clone()))
            })
            .collect()
    }

    pub(super) fn jdt_publish_is_current(
        &self,
        path: &Path,
        server_id: LanguageServerId,
        version: i32,
        cx: &App,
    ) -> bool {
        let Some((tree, path)) = self.worktree_store.read(cx).find_worktree(path, cx) else {
            return false;
        };
        let project_path = ProjectPath {
            worktree_id: tree.read(cx).id(),
            path,
        };
        self.buffer_store
            .read(cx)
            .get_by_path(&project_path)
            .is_some_and(|buffer| {
                self.is_current_document_version(buffer.read(cx), server_id, version)
            })
    }

    pub(crate) fn invalidate_java_commit_reports(&mut self, server: Option<LanguageServerId>) {
        if let Some(local) = self.as_local_mut() {
            for documents in local.buffer_snapshots.values_mut() {
                for (id, snapshots) in documents {
                    if server.is_none_or(|server| *id == server)
                        && let Some(document) = snapshots.last_mut()
                    {
                        document.commit_diagnostics = None;
                    }
                }
            }
        }
    }

    /// Inclusive, zero-based line ranges. Only an explicit report for the unique
    /// current JDT document can prove the absence of warnings or errors.
    pub fn current_java_commit_diagnostics(
        &self,
        path: &ProjectPath,
        cx: &App,
    ) -> Option<Vec<(u32, u32, bool)>> {
        if path.path.extension() != Some("java") || self.downstream_client.is_some() {
            return None;
        }
        let local = self.as_local()?;
        let buffer = self.buffer_store.read(cx).get_by_path(path)?;
        let buffer = buffer.read(cx);
        if !local.registered_buffers.contains_key(&buffer.remote_id())
            || buffer.has_conflict()
            || buffer.file()?.is_private()
        {
            return None;
        }
        let mut documents = local
            .buffer_snapshots
            .get(&buffer.remote_id())?
            .iter()
            .filter(|(id, _)| {
                local.is_running_jdt(**id)
                    && local.language_server_ids.iter().any(|(seed, instance)| {
                        seed.worktree_id == path.worktree_id
                            && seed.name == JDTLS
                            && instance.id == **id
                    })
            });
        let (server, snapshots) = documents.next()?;
        let latest = snapshots.last()?;
        if documents.next().is_some()
            || !self.is_current_document_version(buffer, *server, latest.version)
        {
            return None;
        }
        latest.commit_diagnostics.clone()
    }

    /// Primary JDT diagnostics in the original document's UTF-16 coordinates.
    /// Related locations stay attached to each primary, including locations in other files.
    pub fn java_inspection_diagnostics(
        &self,
        path: &ProjectPath,
    ) -> Vec<(LanguageServerId, DiagnosticEntry<Unclipped<PointUtf16>>)> {
        let Some(local) = self.as_local().filter(|_| self.downstream_client.is_none()) else {
            return Vec::new();
        };
        local
            .java_entries(path)
            .map(|(id, entry)| (id, entry.clone()))
            .collect()
    }

    /// Rebuild the exact problem selected for a fix. A matching range and code
    /// may refer to multiple independent reports, in which case none is safe to choose.
    pub fn java_inspection_lsp_diagnostic(
        &self,
        path: &ProjectPath,
        server_id: LanguageServerId,
        range: lsp::Range,
        code: Option<&NumberOrString>,
        uri: &lsp::Uri,
        cx: &App,
    ) -> Result<lsp::Diagnostic> {
        let local = self
            .as_local()
            .filter(|_| self.downstream_client.is_none())
            .context("Java inspections are local only")?;
        let range = range_from_lsp(range);
        let mut matching = local.java_entries(path).filter(|(id, entry)| {
            *id == server_id && entry.range == range && entry.diagnostic.code.as_ref() == code
        });
        let (_, entry) = matching
            .next()
            .context("Java diagnostic is no longer available")?;
        ensure!(matching.next().is_none(), "Ambiguous Java diagnostic");
        let buffer = self
            .buffer_store
            .read(cx)
            .get_by_path(path)
            .context("Java document closed")?;
        let groups = self.jdt_code_action_tags(buffer.read(cx));
        let tags = groups
            .iter()
            .find(|(id, _)| *id == server_id)
            .map(|(_, tags)| tags.as_ref());
        let entry = entry
            .clone()
            .map_coordinates(|range| range.start.0..range.end.0);
        code_action_diagnostic(&entry, uri, tags)
    }

    /// Includes files containing only hints or information, which have no problem count.
    pub fn java_inspection_paths(&self) -> Vec<ProjectPath> {
        let Some(local) = self.as_local().filter(|_| self.downstream_client.is_none()) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for (&worktree_id, files) in &local.diagnostics {
            for path in files.keys() {
                let path = ProjectPath {
                    worktree_id,
                    path: path.clone(),
                };
                if local.java_entries(&path).next().is_some() {
                    paths.push(path);
                }
            }
        }
        paths.sort_unstable();
        paths
    }

    /// The diagnostic must be borrowed from the same snapshot as the hover position.
    pub fn java_implicit_usage_at(
        &self,
        buffer: &BufferSnapshot,
        position: text::Anchor,
        diagnostic: &Diagnostic,
    ) -> Option<ImplicitUsage> {
        if !diagnostic.is_primary
            || diagnostic.source.as_deref() != Some(JAVA_SOURCE)
            || position.buffer_id != buffer.remote_id()
        {
            return None;
        }
        // Multiple servers may publish identical diagnostics at the same position.
        // Resolve the exact entry selected by the multi-buffer hover.
        let (server_id, _) = buffer
            .diagnostic_entries_in_range_with_server_id(position..position, false)
            .find(|(_, entry)| std::ptr::eq(&entry.diagnostic, diagnostic))?;
        let adapter = self.language_server_adapter_for_id(server_id)?;
        implicit_usage(
            Some(&adapter.name),
            diagnostic.source.as_deref(),
            diagnostic.code.as_ref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Event, Project, lsp_store::OpenLspBufferHandle};
    use fs::FakeFs;
    use futures::{FutureExt as _, StreamExt as _, channel::mpsc::UnboundedReceiver};
    use gpui::{Entity, TestAppContext};
    use language::{
        Buffer, DiagnosticSourceKind, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher,
    };
    use lsp::{
        DiagnosticSeverity, FakeLanguageServer,
        notification::{DidChangeTextDocument, DidOpenTextDocument, PublishDiagnostics},
    };
    use serde_json::json;
    use settings::SettingsStore;
    use std::sync::Arc;
    use util::path;

    async fn java_project(cx: &mut TestAppContext) -> Entity<Project> {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/src"), json!({"A.java":"class A {}", "pom.xml":""}))
            .await;
        let project = Project::test(fs, [path!("/src").as_ref()], cx).await;
        project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )));
        });
        project
    }

    fn register_server(
        project: &Entity<Project>,
        name: &'static str,
        cx: &mut TestAppContext,
    ) -> UnboundedReceiver<FakeLanguageServer> {
        project.read_with(cx, |project, _| {
            project.languages().register_fake_lsp(
                "Java",
                FakeLspAdapter {
                    name,
                    capabilities: lsp::ServerCapabilities {
                        code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                        text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                            lsp::TextDocumentSyncKind::INCREMENTAL,
                        )),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
        })
    }

    async fn open(
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> (Entity<Buffer>, OpenLspBufferHandle) {
        project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/src/A.java"), cx)
            })
            .await
            .expect("open Java buffer")
    }

    fn issue(message: &str) -> lsp::Diagnostic {
        lsp::Diagnostic {
            range: lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 7)),
            source: Some("Java".into()),
            severity: Some(DiagnosticSeverity::HINT),
            message: message.into(),
            ..Default::default()
        }
    }

    fn publish(
        server: &FakeLanguageServer,
        version: Option<i32>,
        diagnostics: Vec<lsp::Diagnostic>,
        cx: &mut TestAppContext,
    ) {
        server.notify::<PublishDiagnostics>(lsp::PublishDiagnosticsParams {
            uri: lsp::Uri::from_file_path(path!("/src/A.java")).expect("Java URI"),
            version,
            diagnostics,
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn java_published_diagnostics_follow_document_and_server_lifetimes(
        cx: &mut TestAppContext,
    ) {
        let project = java_project(cx).await;
        let mut servers = register_server(&project, "jdtls", cx);
        let (buffer, handle) = open(&project, cx).await;
        let mut server = servers.next().await.expect("JDT");
        let initial = server
            .receive_notification::<DidOpenTextDocument>()
            .await
            .text_document
            .version;
        let reports = |cx: &mut TestAppContext| {
            project.read_with(cx, |project, cx| {
                let path = project
                    .find_project_path(path!("/src/A.java"), cx)
                    .expect("project path");
                project
                    .lsp_store()
                    .read(cx)
                    .current_java_commit_diagnostics(&path, cx)
            })
        };
        assert_eq!(reports(cx), None);
        let messages = |cx: &mut TestAppContext| {
            buffer.read_with(cx, |buffer, _| {
                buffer
                    .buffer_diagnostics(None)
                    .into_iter()
                    .map(|entry| entry.diagnostic.message.to_string())
                    .collect::<Vec<_>>()
            })
        };
        buffer.update(cx, |buffer, cx| buffer.edit([(7..7, "bc")], None, cx));
        let change = server.receive_notification::<DidChangeTextDocument>().await;
        assert!(
            change
                .content_changes
                .first()
                .is_some_and(|edit| edit.range.is_some())
        );
        let current = change.text_document.version;
        publish(&server, Some(initial), vec![issue("late")], cx);
        assert!(messages(cx).is_empty());
        publish(
            &server,
            Some(current),
            vec![lsp::Diagnostic {
                severity: Some(DiagnosticSeverity::ERROR),
                ..issue("current")
            }],
            cx,
        );
        assert_eq!(reports(cx), Some(vec![(0, 0, true)]));
        publish(&server, Some(initial), vec![], cx);
        assert_eq!(messages(cx), ["current"]);
        publish(&server, None, vec![issue("unversioned")], cx);
        publish(&server, Some(initial), vec![issue("late")], cx);
        assert_eq!(messages(cx), ["unversioned"]);
        assert_eq!(reports(cx), None);
        publish(&server, Some(current), vec![], cx);
        assert_eq!(reports(cx), Some(vec![]));
        project.update(cx, |project, cx| {
            let server = server.server.server_id();
            project.lsp_store().update(cx, |store, _| {
                store.invalidate_java_commit_reports(Some(server))
            });
        });
        assert!(
            reports(cx).is_none(),
            "An old clean publication must not survive a project update"
        );
        publish(&server, Some(current), vec![], cx);
        assert_eq!(reports(cx), Some(vec![]));
        assert!(messages(cx).is_empty());
        cx.update(|_| drop(handle));
        server
            .receive_notification::<lsp::notification::DidCloseTextDocument>()
            .await;
        assert_eq!(reports(cx), None);
        publish(&server, Some(initial), vec![issue("closed")], cx);
        assert!(messages(cx).is_empty());
        publish(&server, None, vec![issue("workspace")], cx);
        assert_eq!(messages(cx), ["workspace"]);
        let _reopened = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        let reopened = server
            .receive_notification::<DidOpenTextDocument>()
            .await
            .text_document
            .version;
        publish(&server, Some(reopened), vec![issue("reopened")], cx);
        publish(&server, Some(initial), vec![], cx);
        publish(&server, Some(current), vec![], cx);
        assert_eq!(messages(cx), ["reopened"]);
        project.update(cx, |project, cx| {
            project.restart_language_servers_for_buffers(
                vec![buffer.clone()],
                Default::default(),
                cx,
            )
        });
        let mut replacement = servers.next().await.expect("replacement JDT");
        let restarted = replacement
            .receive_notification::<DidOpenTextDocument>()
            .await
            .text_document
            .version;
        assert_eq!(restarted, 0);
        publish(&replacement, Some(restarted), vec![issue("restarted")], cx);
        publish(&server, None, vec![issue("stopped")], cx);
        assert_eq!(messages(cx), ["restarted"]);
    }

    #[gpui::test]
    async fn java_retained_diagnostics_cannot_fix_another_document_version(
        cx: &mut TestAppContext,
    ) {
        use crate::lsp_command::{GetCodeActions, LspCommand as _};

        let project = java_project(cx).await;
        let mut servers = register_server(&project, "jdtls", cx);
        let (buffer, handle) = open(&project, cx).await;
        cx.run_until_parked();
        let server = servers.try_recv().expect("JDT");
        let uri = lsp::Uri::from_file_path(path!("/src/A.java")).expect("Java URI");
        let (store, path) = project.read_with(cx, |project, cx| {
            (
                project.lsp_store(),
                project
                    .find_project_path(path!("/src/A.java"), cx)
                    .expect("project path"),
            )
        });
        let problem = lsp::Diagnostic {
            code: Some(NumberOrString::Number(42)),
            data: Some(json!({"proposal": 81})),
            tags: Some(vec![lsp::DiagnosticTag::DEPRECATED]),
            ..issue("same position")
        };
        let id = server.server.server_id();
        let version = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            store
                .read_with(cx, |store, cx| {
                    store.current_document_version(buffer.read(cx), id)
                })
                .expect("registered document")
        };
        let verify = |eligible: bool, cx: &mut TestAppContext| {
            store.read_with(cx, |store, cx| {
                assert_eq!(store.java_inspection_diagnostics(&path).len(), 1);
                let candidate = store.java_inspection_lsp_diagnostic(
                    &path,
                    id,
                    problem.range,
                    problem.code.as_ref(),
                    &uri,
                    cx,
                );
                let buffer = buffer.read(cx);
                let request = GetCodeActions {
                    range: text::Anchor::min_max_range_for_buffer(buffer.remote_id()),
                    kinds: None,
                    jdt_tags: store.jdt_code_action_tags(buffer),
                };
                let context = request
                    .to_lsp(Path::new(path!("/src/A.java")), buffer, &server.server, cx)
                    .expect("editor request")
                    .context
                    .diagnostics;
                assert_eq!(
                    (candidate.is_ok(), !context.is_empty()),
                    (eligible, eligible)
                );
                if eligible {
                    assert_eq!(candidate.expect("current diagnostic"), problem);
                    assert_eq!(context.as_slice(), std::slice::from_ref(&problem));
                }
            });
        };
        let initial = version(cx);
        publish(&server, Some(initial), vec![problem.clone()], cx);
        verify(true, cx);
        // GPUI drains release observers after an update. Re-registering in
        // that same turn would keep the original document open.
        cx.update(|_| drop(handle));
        cx.run_until_parked();
        assert!(
            store
                .read_with(cx, |store, cx| store
                    .current_document_version(buffer.read(cx), id))
                .is_none()
        );
        let reopened = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        let reopened_version = version(cx);
        assert_ne!(reopened_version, initial);
        verify(false, cx);
        publish(&server, None, vec![problem.clone()], cx);
        verify(true, cx);
        buffer.update(cx, |buffer, cx| buffer.edit([(6..7, "B")], None, cx));
        let changed = version(cx);
        publish(&server, Some(reopened_version), vec![problem.clone()], cx);
        verify(false, cx);
        publish(&server, Some(changed), vec![problem.clone()], cx);
        verify(true, cx);
        cx.update(|_| drop(reopened));
        cx.run_until_parked();
        publish(&server, None, vec![problem.clone()], cx);
        let _again = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        assert_ne!(version(cx), changed);
        verify(false, cx);
    }

    #[gpui::test]
    async fn java_hint_publications_and_clears_emit_updates(cx: &mut TestAppContext) {
        let project = java_project(cx).await;
        let mut servers = register_server(&project, "jdtls", cx);
        let (_buffer, _handle) = open(&project, cx).await;
        let server = servers.next().await.expect("JDT");
        cx.run_until_parked();
        let path = project
            .read_with(cx, |project, cx| {
                project.find_project_path(path!("/src/A.java"), cx)
            })
            .expect("project path");
        let mut events = cx.events(&project);
        for message in [Some("first"), Some("second"), Some("second"), None] {
            publish(&server, None, message.into_iter().map(issue).collect(), cx);
            let updates = std::iter::from_fn(|| events.next().now_or_never().flatten())
                .filter_map(|event| match event {
                    Event::DiagnosticsUpdated {
                        language_server_id,
                        paths,
                    } if language_server_id == server.server.server_id() => Some(paths),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(updates.as_slice(), std::slice::from_ref(&path));
            project.read_with(cx, |project, cx| {
                let store = project.lsp_store();
                let store = store.read(cx);
                assert_eq!(
                    store.java_inspection_paths(),
                    message
                        .map(|_| path.clone())
                        .into_iter()
                        .collect::<Vec<_>>()
                );
                let entries = store.java_inspection_diagnostics(&path);
                assert_eq!(
                    entries
                        .first()
                        .map(|(_, entry)| entry.diagnostic.message.as_str()),
                    message
                );
            });
        }
    }

    #[gpui::test]
    async fn java_inspection_keeps_independent_reports_private_and_related(
        cx: &mut TestAppContext,
    ) {
        let project = java_project(cx).await;
        let mut servers = register_server(&project, "jdtls", cx);
        let mut others = register_server(&project, "other-java", cx);
        let (_buffer, _handle) = open(&project, cx).await;
        let server = servers.next().await.expect("JDT");
        let other = others.next().await.expect("second server");
        cx.run_until_parked();
        let (store, path) = project.read_with(cx, |project, cx| {
            (
                project.lsp_store(),
                project
                    .find_project_path(path!("/src/A.java"), cx)
                    .expect("project path"),
            )
        });
        let pom = lsp::Uri::from_file_path(path!("/src/pom.xml")).expect("pom URI");
        server.notify::<PublishDiagnostics>(lsp::PublishDiagnosticsParams {
            uri: pom.clone(),
            version: None,
            diagnostics: vec![issue("not Java")],
        });
        publish(&other, None, vec![issue("same source, wrong server")], cx);
        publish(
            &server,
            None,
            vec![
                issue("first"),
                lsp::Diagnostic {
                    related_information: Some(vec![
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(pom, issue("").range),
                            message: "other file".to_owned(),
                        },
                        lsp::DiagnosticRelatedInformation {
                            location: lsp::Location::new(
                                lsp::Uri::from_file_path(path!("/src/A.java")).expect("Java URI"),
                                issue("").range,
                            ),
                            message: "in document".to_owned(),
                        },
                    ]),
                    data: Some(json!({"index": 2})),
                    ..issue("second")
                },
                lsp::Diagnostic {
                    source: Some("Spring".into()),
                    ..issue("wrong source")
                },
            ],
            cx,
        );
        store.read_with(cx, |store, cx| {
            assert_eq!(
                store.java_inspection_paths().as_slice(),
                std::slice::from_ref(&path)
            );
            let entries = store.java_inspection_diagnostics(&path);
            assert_eq!(entries.len(), 2);
            assert!(
                entries
                    .iter()
                    .all(|(id, entry)| *id == server.server.server_id()
                        && entry.diagnostic.is_primary)
            );
            let (_, second) = entries.last().expect("second report");
            assert!(
                store
                    .java_inspection_lsp_diagnostic(
                        &path,
                        server.server.server_id(),
                        issue("").range,
                        None,
                        &lsp::Uri::from_file_path(path!("/src/A.java")).expect("Java URI"),
                        cx,
                    )
                    .is_err()
            );
            assert_eq!(second.diagnostic.message.as_str(), "second");
            assert_eq!(second.diagnostic.data, Some(json!({"index": 2})));
            assert_eq!(
                second
                    .related_information
                    .as_deref()
                    .expect("related")
                    .len(),
                2
            );
        });
        project
            .update(cx, |project, cx| project.shared(83, cx))
            .expect("test share");
        store.read_with(cx, |store, _| {
            assert!(store.java_inspection_paths().is_empty());
            assert!(store.java_inspection_diagnostics(&path).is_empty());
        });
        project
            .update(cx, |project, cx| project.unshare(cx))
            .expect("test unshare");
        assert_eq!(
            store.read_with(cx, |store, _| store
                .java_inspection_diagnostics(&path)
                .len()),
            2
        );
    }

    #[gpui::test]
    async fn java_code_actions_preserve_only_the_target_servers_original_diagnostics(
        cx: &mut TestAppContext,
    ) {
        let project = java_project(cx).await;
        let mut servers = register_server(&project, "jdtls", cx);
        let mut others = register_server(&project, "other-java", cx);
        let (buffer, _handle) = open(&project, cx).await;
        let server = servers.next().await.expect("JDT");
        let other = others.next().await.expect("second server");
        cx.run_until_parked();
        let uri = lsp::Uri::from_file_path(path!("/src/A.java")).expect("Java URI");
        let first = lsp::Diagnostic {
            code: Some(NumberOrString::String("570425421".into())),
            code_description: Some(lsp::CodeDescription {
                href: Some(uri.clone()),
            }),
            tags: Some(vec![lsp::DiagnosticTag::UNNECESSARY]),
            data: Some(json!({"opaque": 17})),
            related_information: Some(vec![lsp::DiagnosticRelatedInformation {
                location: lsp::Location::new(uri.clone(), issue("").range),
                message: "same location".into(),
            }]),
            ..issue("  unused field\n")
        };
        let second = lsp::Diagnostic {
            code: Some(NumberOrString::Number(42)),
            tags: Some(vec![lsp::DiagnosticTag::DEPRECATED]),
            ..issue("deprecated")
        };
        publish(&server, None, vec![first.clone(), second.clone()], cx);
        publish(&other, None, vec![issue("foreign")], cx);
        let (store, sonar, path) = project.read_with(cx, |project, cx| {
            (
                project.lsp_store(),
                project.languages().next_language_server_id(),
                project
                    .find_project_path(path!("/src/A.java"), cx)
                    .expect("project path"),
            )
        });
        store.read_with(cx, |store, cx| {
            for expected in [&first, &second] {
                let diagnostic = store
                    .java_inspection_lsp_diagnostic(
                        &path,
                        server.server.server_id(),
                        expected.range,
                        expected.code.as_ref(),
                        &uri,
                        cx,
                    )
                    .expect("unambiguous JDT report");
                assert_eq!(&diagnostic, expected);
            }
            assert!(
                store
                    .java_inspection_lsp_diagnostic(
                        &path,
                        other.server.server_id(),
                        first.range,
                        first.code.as_ref(),
                        &uri,
                        cx,
                    )
                    .is_err()
            );
        });
        store.update(cx, |store, cx| {
            store
                .update_diagnostics(
                    sonar,
                    lsp::PublishDiagnosticsParams {
                        uri,
                        version: None,
                        diagnostics: vec![lsp::Diagnostic {
                            source: Some("Sonar · Luma Code Quality".into()),
                            ..issue("local only")
                        }],
                    },
                    None,
                    DiagnosticSourceKind::Other,
                    &[],
                    cx,
                )
                .expect("publish Sonar");
        });
        let mut request = server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(
            move |params, _| {
                let diagnostics = params.context.diagnostics;
                assert_eq!(diagnostics.len(), 2);
                assert!(diagnostics.contains(&first));
                assert!(diagnostics.contains(&second));
                async { Ok(None) }
            },
        );
        let mut other_request =
            other.set_request_handler::<lsp::request::CodeActionRequest, _, _>(|params, _| {
                assert_eq!(params.context.diagnostics, vec![issue("foreign")]);
                async { Ok(None) }
            });
        project
            .update(cx, |project, cx| {
                project.code_actions(&buffer, 0..buffer.read(cx).len(), None, cx)
            })
            .await
            .expect("code actions");
        request.next().await.expect("JDT request");
        other_request.next().await.expect("second request");
    }

    #[test]
    fn java_unused_diagnostic_matches_only_known_jdt_problems() {
        for (code, usage) in [
            (570425421, ImplicitUsage::Field),
            (603979894, ImplicitUsage::Method),
            (536870974, ImplicitUsage::Parameter),
        ] {
            for code in [
                NumberOrString::Number(code),
                NumberOrString::String(code.to_string()),
            ] {
                assert_eq!(
                    implicit_usage(Some(&JDTLS), Some("Java"), Some(&code)),
                    Some(usage)
                );
                assert_eq!(
                    implicit_usage(Some(&JDTLS), Some("Spring"), Some(&code)),
                    None
                );
                assert_eq!(implicit_usage(Some(&JDTLS), None, Some(&code)), None);
                assert_eq!(
                    implicit_usage(
                        Some(&LanguageServerName::new_static("other")),
                        Some("Java"),
                        Some(&code)
                    ),
                    None
                );
                assert_eq!(implicit_usage(None, Some("Java"), Some(&code)), None);
            }
        }

        for code in [
            536870973, 268435844, 67108967, 536871061, 536871073, 16777233, 67108964,
        ] {
            assert_eq!(
                implicit_usage(
                    Some(&JDTLS),
                    Some("Java"),
                    Some(&NumberOrString::Number(code))
                ),
                None
            );
        }
        assert_eq!(implicit_usage(Some(&JDTLS), Some("Java"), None), None);
        assert_eq!(
            implicit_usage(
                Some(&JDTLS),
                Some("Java"),
                Some(&NumberOrString::String("unused".into()))
            ),
            None
        );
    }
}
