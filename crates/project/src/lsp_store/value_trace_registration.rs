use super::*;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::TestAppContext;
use language::FakeLspAdapter;
use lsp::{
    FakeLanguageServer,
    notification::{DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument},
    request::ApplyWorkspaceEdit,
};
use serde_json::json;
use util::path;

async fn project(cx: &mut TestAppContext) -> Entity<Project> {
    let project = project_without_trust(cx).await;
    trust_project(&project, cx);
    project
}

async fn project_without_trust(cx: &mut TestAppContext) -> Entity<Project> {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(Version::new(0, 0, 0), cx);
    });
    let root = Path::new(path!("/app"));
    let other = Path::new(path!("/other"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        root,
        json!({"main.rs":"fn main() {}", "target.rs":"fn target() {}"}),
    )
    .await;
    fs.insert_tree(other, json!({"target.rs":"fn other() {}"}))
        .await;
    let project = Project::test(fs, [root, other], cx).await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    project
}

fn trust_project(project: &Entity<Project>, cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::trusted_worktrees::init(Default::default(), cx);
        let project = project.read(cx);
        let store = project.worktree_store();
        let paths = project
            .visible_worktrees(cx)
            .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
            .collect();
        crate::trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(&store, paths, cx);
            });
    });
}

async fn buffers(
    project: &Entity<Project>,
    cx: &mut TestAppContext,
) -> (OpenLspBufferHandle, Entity<Buffer>, Entity<LspStore>) {
    let (_, source) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path!("/app/main.rs"), cx)
        })
        .await
        .expect("source");
    let target = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/app/target.rs"), cx)
        })
        .await
        .expect("target");
    cx.run_until_parked();
    let store = project.read_with(cx, |project, _| project.lsp_store());
    (source, target, store)
}

type Events = Arc<Mutex<Vec<&'static str>>>;

fn adapter(
    project: &Entity<Project>,
    name: &'static str,
    cx: &mut TestAppContext,
) -> (UnboundedReceiver<FakeLanguageServer>, Events) {
    let events = Events::default();
    let servers = project.read_with(cx, |project, _| {
        let events = events.clone();
        project.languages().register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                name,
                initializer: Some(Box::new(move |server| observe_target(server, &events))),
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                        lsp::TextDocumentSyncKind::INCREMENTAL,
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    });
    (servers, events)
}

fn observe_target(server: &FakeLanguageServer, events: &Events) {
    let opened = events.clone();
    server
        .server
        .on_notification::<DidOpenTextDocument, _>(move |params, _| {
            if params.text_document.uri.as_str().ends_with("/target.rs") {
                opened.lock().push("open");
            }
        })
        .detach();
    let changed = events.clone();
    server
        .server
        .on_notification::<DidChangeTextDocument, _>(move |params, _| {
            if params.text_document.uri.as_str().ends_with("/target.rs") {
                changed.lock().push("change");
            }
        })
        .detach();
    let closed = events.clone();
    server
        .server
        .on_notification::<DidCloseTextDocument, _>(move |params, _| {
            if params.text_document.uri.as_str().ends_with("/target.rs") {
                closed.lock().push("close");
            }
        })
        .detach();
}

async fn edits_allowed(server: &FakeLanguageServer) -> bool {
    server
        .request::<ApplyWorkspaceEdit>(
            serde_json::from_value(json!({"edit":{}})).expect("empty workspace edit"),
            Duration::from_secs(5),
        )
        .await
        .into_response()
        .expect("applyEdit response")
        .applied
}

fn trace(
    store: &Entity<LspStore>,
    buffer: &Entity<Buffer>,
    server: LanguageServerId,
    cx: &mut TestAppContext,
) -> Option<OpenLspBufferHandle> {
    store.update(cx, |store, cx| {
        store.register_value_trace_buffer(buffer, server, cx)
    })
}

#[gpui::test]
async fn value_trace_registration_shares_only_the_selected_document(cx: &mut TestAppContext) {
    let project = project(cx).await;
    let (mut other, other_events) = adapter(&project, "other", cx);
    let (mut selected, selected_events) = adapter(&project, "selected", cx);
    let (_source, target, store) = buffers(&project, cx).await;
    let selected = selected.next().await.expect("selected");
    let other = other.next().await.expect("other");
    let server = selected.server.server_id();
    let guard = store
        .read_with(cx, |store, _| store.prevent_workspace_edits(server))
        .expect("running");
    let first = trace(&store, &target, server, cx).expect("first trace");
    let second = trace(&store, &target, server, cx).expect("second trace");
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open"]);
    assert!(other_events.lock().is_empty());
    assert!(!edits_allowed(&selected).await);
    assert!(edits_allowed(&other).await);
    let editor = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&target, cx)
    });
    cx.update(|_| drop(first));
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open"]);
    assert_eq!(*other_events.lock(), ["open"]);
    cx.update(|_| drop(editor));
    cx.run_until_parked();
    assert_eq!(*other_events.lock(), ["open", "close"]);
    assert_eq!(*selected_events.lock(), ["open"]);
    target.update(cx, |buffer, cx| buffer.edit([(0..0, "pub ")], None, cx));
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open", "change"]);
    assert!(!edits_allowed(&selected).await);
    drop(guard);
    assert!(edits_allowed(&selected).await);
    cx.update(|_| drop(second));
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open", "change", "close"]);
    assert_eq!(*other_events.lock(), ["open", "close"]);
    assert!(
        store
            .read_with(cx, |store, cx| store
                .current_document_version(target.read(cx), server))
            .is_none()
    );
}

#[gpui::test]
async fn value_trace_registration_rejects_unrouted_and_skips_late_servers(cx: &mut TestAppContext) {
    let project = project(cx).await;
    let (mut servers, selected_events) = adapter(&project, "selected", cx);
    let (_source, target, store) = buffers(&project, cx).await;
    let selected = servers.next().await.expect("selected");
    let server = selected.server.server_id();
    let unrouted = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/other/target.rs"), cx)
        })
        .await
        .expect("unrouted");
    cx.run_until_parked();
    assert!(trace(&store, &target, server, cx).is_none());
    let _guard = store
        .read_with(cx, |store, _| store.prevent_workspace_edits(server))
        .expect("running");
    assert!(trace(&store, &unrouted, server, cx).is_none());
    let handle = trace(&store, &target, server, cx).expect("selected");
    cx.run_until_parked();
    assert!(servers.next().now_or_never().is_none());
    let (mut late, late_events) = adapter(&project, "late", cx);
    let _late = late.next().await.expect("late");
    cx.run_until_parked();
    assert!(late_events.lock().is_empty());
    let editor = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&target, cx)
    });
    cx.update(|_| drop(handle));
    let again = trace(&store, &target, server, cx).expect("editor already open");
    cx.update(|_| drop(again));
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open"]);
    assert_eq!(*late_events.lock(), ["open"]);
    cx.update(|_| drop(editor));
    cx.run_until_parked();
    assert_eq!(*selected_events.lock(), ["open", "close"]);
    assert_eq!(*late_events.lock(), ["open", "close"]);
}

#[gpui::test]
async fn value_trace_registration_releases_each_instance_and_ignores_stale_handles(
    cx: &mut TestAppContext,
) {
    let project = project(cx).await;
    let (mut first, first_events) = adapter(&project, "first", cx);
    let (mut second, second_events) = adapter(&project, "second", cx);
    let (_source, target, store) = buffers(&project, cx).await;
    let first = first.next().await.expect("first").server.server_id();
    let second = second.next().await.expect("second").server.server_id();
    let _guards = [first, second].map(|id| {
        store
            .read_with(cx, |store, _| store.prevent_workspace_edits(id))
            .expect("running")
    });
    let old = trace(&store, &target, first, cx).expect("first trace");
    let other = trace(&store, &target, second, cx).expect("independent trace");
    let replacement = store.update(cx, |store, cx| {
        drop(old);
        store
            .register_value_trace_buffer(&target, first, cx)
            .expect("replacement before release")
    });
    cx.update(|_| drop(other));
    cx.run_until_parked();
    assert_eq!(*first_events.lock(), ["open"]);
    assert_eq!(*second_events.lock(), ["open", "close"]);

    project.update(cx, |project, cx| {
        project.set_language_for_buffer(&target, language::PLAIN_TEXT.clone(), cx);
        project.set_language_for_buffer(&target, language::rust_lang(), cx);
    });
    let current = trace(&store, &target, first, cx).expect("new document");
    cx.update(|_| drop(replacement));
    cx.run_until_parked();
    assert_eq!(*first_events.lock(), ["open", "close", "open"]);
    cx.update(|_| drop(current));
    cx.run_until_parked();
    assert_eq!(*first_events.lock(), ["open", "close", "open", "close"]);
    assert_eq!(*second_events.lock(), ["open", "close"]);
}

#[gpui::test]
async fn value_trace_registration_revocation_detaches_held_traces_but_keeps_editors(
    cx: &mut TestAppContext,
) {
    let project = project(cx).await;
    let (mut servers, events) = adapter(&project, "selected", cx);
    let (_source, target, store) = buffers(&project, cx).await;
    let server = servers.next().await.expect("server").server.server_id();
    let guard = store
        .read_with(cx, |store, _| store.prevent_workspace_edits(server))
        .expect("running");
    let old = trace(&store, &target, server, cx).expect("initial trace");
    drop(guard);
    let worktrees = project.read_with(cx, |project, _| project.worktree_store());
    let tree = target.read_with(cx, |target, cx| {
        target.file().expect("target file").worktree_id(cx)
    });
    let paths = HashSet::from_iter([PathTrust::Worktree(tree)]);
    let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust"));

    cx.update(|cx| {
        // This earlier edit queues a callback that will read the final buffer,
        // including the edit made after revocation, before Restricted is delivered.
        target.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// queued\n")], None, cx)
        });
        assert!(
            store
                .read(cx)
                .current_document_version(target.read(cx), server)
                .is_none()
        );
        trust.update(cx, |trust, cx| {
            trust.restrict(worktrees.downgrade(), paths.clone(), cx)
        });
        target.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// revoked\n")], None, cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close"]);
    let _guard = store
        .read_with(cx, |store, _| store.prevent_workspace_edits(server))
        .expect("running");
    assert!(trace(&store, &target, server, cx).is_none());
    trust.update(cx, |trust, cx| trust.trust(&worktrees, paths.clone(), cx));
    target.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// restored\n")], None, cx)
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close"]);

    let fresh = trace(&store, &target, server, cx).expect("fresh trace");
    cx.update(|_| drop(old));
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close", "open"]);
    let editor = project.update(cx, |project, cx| {
        project.register_buffer_with_language_servers(&target, cx)
    });
    trust.update(cx, |trust, cx| {
        trust.restrict(worktrees.downgrade(), paths.clone(), cx);
        trust.trust(&worktrees, paths, cx);
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close", "open"]);
    cx.update(|_| drop(editor));
    target.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// no editor\n")], None, cx)
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close", "open", "close"]);
    cx.update(|_| drop(fresh));
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close", "open", "close"]);
}

#[gpui::test]
async fn value_trace_registration_tracks_late_trust_and_ignores_other_projects(
    cx: &mut TestAppContext,
) {
    let project = project_without_trust(cx).await;
    let (mut servers, events) = adapter(&project, "selected", cx);
    let (_source, target, store) = buffers(&project, cx).await;
    let server = servers.next().await.expect("server").server.server_id();
    let _guard = store
        .read_with(cx, |store, _| store.prevent_workspace_edits(server))
        .expect("running");
    assert!(trace(&store, &target, server, cx).is_none());
    trust_project(&project, cx);
    let _held = trace(&store, &target, server, cx).expect("authorized trace");
    let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust"));
    let other = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let unrelated = other.read_with(cx, |other, _| other.worktree_store().downgrade());
    trust.update(cx, |trust, cx| {
        trust.restrict(unrelated, HashSet::default(), cx)
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open"]);
    cx.update(|cx| drop(cx.remove_global::<TrustedWorktrees>()));
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close"]);
    trust_project(&project, cx);
    let _replacement = trace(&store, &target, server, cx).expect("replacement authority");
    let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("new trust"));
    trust.update(cx, |trust, cx| trust.clear_trusted_paths(cx));
    target.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// revoked\n")], None, cx)
    });
    cx.run_until_parked();
    assert_eq!(*events.lock(), ["open", "close", "open", "close"]);
    assert!(trace(&store, &target, server, cx).is_none());
}
