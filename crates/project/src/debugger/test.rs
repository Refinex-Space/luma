#![expect(clippy::result_large_err)]
use std::{path::Path, sync::Arc};

use dap::client::DebugAdapterClient;
use gpui::{App, Subscription};

use super::session::{Session, SessionStateEvent};

pub fn intercept_debug_sessions<T: Fn(&Arc<DebugAdapterClient>) + 'static>(
    cx: &mut gpui::TestAppContext,
    configure: T,
) -> Subscription {
    cx.update(|cx| {
        let configure = Arc::new(configure);
        cx.observe_new::<Session>(move |_, _, cx| {
            let configure = configure.clone();
            cx.subscribe_self(move |session, event, cx| {
                let configure = configure.clone();
                if matches!(event, SessionStateEvent::Running) {
                    let client = session.adapter_client().unwrap();
                    register_default_handlers(session, &client, cx);
                    configure(&client);
                }
            })
            .detach();
        })
    })
}

fn register_default_handlers(session: &Session, client: &Arc<DebugAdapterClient>, cx: &mut App) {
    client.on_request::<dap::requests::Initialize, _>(move |_, _| Ok(Default::default()));
    let paths = session.breakpoint_store.read(cx).breakpoint_paths();

    client.on_request::<dap::requests::SetBreakpoints, _>(move |_, args| {
        let p = Arc::from(Path::new(&args.source.path.unwrap()));
        if !paths.contains(&p) {
            panic!("Sent breakpoints for path without any")
        }

        Ok(dap::SetBreakpointsResponse {
            breakpoints: Vec::default(),
        })
    });

    client.on_request::<dap::requests::Launch, _>(move |_, _| Ok(()));

    client.on_request::<dap::requests::SetExceptionBreakpoints, _>(move |_, _| {
        Ok(dap::SetExceptionBreakpointsResponse { breakpoints: None })
    });

    client.on_request::<dap::requests::Disconnect, _>(move |_, _| Ok(()));

    client.on_request::<dap::requests::Threads, _>(move |_, _| {
        Ok(dap::ThreadsResponse { threads: vec![] })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FakeFs, Project,
        debugger::session::SessionEndReason,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use dap::{DapRegistry, FakeAdapter, adapters::DebugTaskDefinition};
    use gpui::TestAppContext;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use util::path;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Change {
        None,
        Retrust,
        RemoveRoot,
        Selection,
        ChildSelection,
    }

    #[derive(Default)]
    struct Requests {
        initialize: AtomicUsize,
        launch: AtomicUsize,
        attach: AtomicUsize,
        disconnect: AtomicUsize,
        terminate_debuggee: AtomicBool,
    }

    async fn check_handshake(request: &'static str, change: Change, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
            DapRegistry::global(cx).add_adapter(Arc::new(FakeAdapter::new()));
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/app"), json!({"source": ""})).await;
        let project = Project::test_with_worktree_trust(fs, [path!("/app").as_ref()], cx).await;
        let (store, roots, root, trust) = project.read_with(cx, |project, cx| {
            (
                project.dap_store(),
                project.worktree_store(),
                project.visible_worktrees(cx).next().expect("project root"),
                TrustedWorktrees::try_get_global(cx).expect("trust policy"),
            )
        });
        let tree = root.read_with(cx, |root, _| root.id());
        let paths = move || [PathTrust::Worktree(tree)].into_iter().collect();
        let access = trust.update(cx, |trust, cx| {
            trust.trust(&roots, paths(), cx);
            trust
                .worktree_trust_version(&roots, tree, cx)
                .expect("initial grant")
        });
        let requests = Arc::new(Requests::default());
        let selection = Arc::new(AtomicBool::new(true));
        let _adapter = intercept_debug_sessions(cx, {
            let requests = requests.clone();
            let selection = selection.clone();
            move |client| {
                client.on_request::<dap::requests::Initialize, _>({
                    let requests = requests.clone();
                    let selection = selection.clone();
                    move |_, _| {
                        let previous = requests.initialize.fetch_add(1, Ordering::SeqCst);
                        if change == Change::Selection
                            || (change == Change::ChildSelection && previous == 1)
                        {
                            selection.store(false, Ordering::SeqCst);
                        }
                        Ok(Default::default())
                    }
                });
                client.on_request::<dap::requests::Launch, _>({
                    let requests = requests.clone();
                    move |_, _| {
                        requests.launch.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                });
                client.on_request::<dap::requests::Attach, _>({
                    let requests = requests.clone();
                    move |_, _| {
                        requests.attach.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                });
                client.on_request::<dap::requests::Disconnect, _>({
                    let requests = requests.clone();
                    move |_, args| {
                        requests.disconnect.fetch_add(1, Ordering::SeqCst);
                        if args.terminate_debuggee == Some(true) {
                            requests.terminate_debuggee.store(true, Ordering::SeqCst);
                        }
                        Ok(())
                    }
                });
            }
        });
        let definition = DebugTaskDefinition {
            label: "Fixture".into(),
            adapter: FakeAdapter::ADAPTER_NAME.into(),
            config: json!({"request": request}),
            tcp_connection: None,
        };
        let parent = if change == Change::ChildSelection {
            let parent = store.update(cx, |store, cx| {
                store.new_session(
                    Some("Parent".into()),
                    definition.adapter.clone(),
                    Default::default(),
                    None,
                    Default::default(),
                    cx,
                )
            });
            store
                .update(cx, |store, cx| {
                    store.boot_session(parent.clone(), definition.clone(), root.clone(), cx)
                })
                .await
                .expect("parent handshake");
            assert!(parent.read_with(cx, |parent, _| parent.is_started()));
            Some(parent)
        } else {
            None
        };
        let parent_count = usize::from(parent.is_some());
        let session = store.update(cx, |store, cx| {
            store.new_session(
                Some(definition.label.clone()),
                definition.adapter.clone(),
                Default::default(),
                parent.clone(),
                Default::default(),
                cx,
            )
        });
        let _before_initialize_reply = cx.update(|cx| {
            let project = project.clone();
            let trust = trust.clone();
            let roots = roots.clone();
            cx.subscribe(&session, move |_, event: &SessionStateEvent, cx| {
                if !matches!(event, SessionStateEvent::Running) {
                    return;
                }
                match change {
                    Change::Retrust => trust.update(cx, |trust, cx| {
                        trust.restrict(roots.downgrade(), paths(), cx);
                        trust.trust(&roots, paths(), cx);
                        let next = trust
                            .worktree_trust_version(&roots, tree, cx)
                            .expect("new grant");
                        assert_ne!(next, access);
                    }),
                    Change::RemoveRoot => project.update(cx, |project, cx| {
                        project.remove_worktree(tree, cx);
                        assert!(project.worktree_for_id(tree, cx).is_none());
                    }),
                    Change::None | Change::Selection | Change::ChildSelection => {}
                }
            })
        });
        let result = store
            .update(cx, |store, cx| {
                store.boot_session_checked(
                    session.clone(),
                    definition,
                    root,
                    move |_| selection.load(Ordering::SeqCst),
                    cx,
                )
            })
            .await;
        cx.run_until_parked();
        let valid = change == Change::None;
        assert_eq!(requests.initialize.load(Ordering::SeqCst), 1 + parent_count);
        assert_eq!(
            requests.launch.load(Ordering::SeqCst),
            parent_count + usize::from(valid && request == "launch"),
            "{change:?}"
        );
        assert_eq!(
            requests.attach.load(Ordering::SeqCst),
            usize::from(valid && request == "attach"),
            "{change:?}"
        );
        assert_eq!(result.is_ok(), valid, "{result:?}");
        if valid {
            trust.update(cx, |trust, cx| {
                trust.restrict(roots.downgrade(), paths(), cx)
            });
            cx.run_until_parked();
            assert_eq!(requests.disconnect.load(Ordering::SeqCst), 0);
            assert!(session.update(cx, |session, cx| !session.is_terminated()
                && !session.can_restart(cx)));
            session
                .update(cx, |session, cx| {
                    session.end_session(SessionEndReason::AdapterTerminated, cx)
                })
                .await;
        } else {
            session.update(cx, |session, cx| session.shutdown(cx)).await;
        }
        cx.run_until_parked();
        assert_eq!(requests.disconnect.load(Ordering::SeqCst), 1);
        if let Some(parent) = parent {
            assert!(parent.read_with(cx, |parent, _| !parent.is_terminated()
                && parent.child_session_ids().is_empty()));
            assert_eq!(store.read_with(cx, |store, _| store.sessions().count()), 1);
            parent
                .update(cx, |parent, cx| {
                    parent.end_session(SessionEndReason::AdapterTerminated, cx)
                })
                .await;
            cx.run_until_parked();
            assert_eq!(requests.disconnect.load(Ordering::SeqCst), 2);
        }
        assert!(!requests.terminate_debuggee.load(Ordering::SeqCst));
        assert!(store.read_with(cx, |store, _| store.sessions().next().is_none()));
    }

    #[gpui::test]
    async fn debugger_java_process_exit_comes_from_the_child_not_jdi(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let store = project.read_with(cx, |project, _| project.dap_store());
        let session = store.update(cx, |store, cx| {
            store.new_session(
                None,
                dap::JAVA_JDT.into(),
                Default::default(),
                None,
                Default::default(),
                cx,
            )
        });
        let vm_death = || {
            Box::new(dap::messages::Events::Exited(dap::ExitedEvent {
                exit_code: 0,
            }))
        };
        session.update(cx, |session, cx| {
            session.record_java_process(123, cx);
            session.handle_dap_event(vm_death(), cx);
            assert_eq!(
                session.process_exit_code(),
                None,
                "JDI VMDeathEvent cannot supply the JVM exit code"
            );
            assert_eq!(
                session.thread_status(crate::debugger::session::ThreadId(1)),
                crate::debugger::session::ThreadStatus::Exited
            );
            session.record_process_exit(1, cx);
            session.handle_dap_event(vm_death(), cx);
            assert_eq!(session.process_exit_code(), Some(1));
            assert_eq!(session.process_id(), Some(123));
        });
        session.update(cx, |session, cx| session.shutdown(cx)).await;
    }

    #[gpui::test]
    async fn debugger_late_continue_cannot_clear_a_new_exception(cx: &mut TestAppContext) {
        use crate::debugger::session::{ThreadId, ThreadStatus};
        use dap::{StoppedEventReason, messages::Events};
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
            DapRegistry::global(cx).add_adapter(Arc::new(FakeAdapter::new()));
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/app"), json!({"main.rs":""})).await;
        let project = Project::test_with_worktree_trust(fs, [path!("/app").as_ref()], cx).await;
        let (store, root, roots) = project.read_with(cx, |project, cx| {
            let root = project.visible_worktrees(cx).next().expect("root");
            let roots = project.worktree_store();
            (project.dap_store(), root, roots)
        });
        cx.update(|cx| {
            let tree = root.read(cx).id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &roots,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        let _adapter = intercept_debug_sessions(cx, |client| {
            client.on_request::<dap::requests::Continue, _>(|_, _| {
                Ok(dap::ContinueResponse {
                    all_threads_continued: Some(true),
                })
            });
            client.on_request::<dap::requests::Next, _>(|_, _| Ok(()));
        });
        let definition = DebugTaskDefinition {
            label: "Late response".into(),
            adapter: FakeAdapter::ADAPTER_NAME.into(),
            config: json!({"request": "launch"}),
            tcp_connection: None,
        };
        let session = store.update(cx, |store, cx| {
            store.new_session(
                Some(definition.label.clone()),
                definition.adapter.clone(),
                Default::default(),
                None,
                Default::default(),
                cx,
            )
        });
        store
            .update(cx, |store, cx| {
                store.boot_session(session.clone(), definition, root, cx)
            })
            .await
            .expect("handshake");
        let file = Path::new(path!("/app/main.rs"));
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(file, cx))
            .await
            .expect("debug source");
        let position = buffer.read_with(cx, |buffer, _| buffer.anchor_after(0));
        let thread = ThreadId(1);
        let stop = |reason: &str| {
            Box::new(Events::Stopped(
                serde_json::from_value(json!({
                    "reason":reason, "threadId":thread.0, "allThreadsStopped":true
                }))
                .expect("pause"),
            ))
        };
        session.update(cx, |session, cx| {
            session.handle_dap_event(stop("breakpoint"), cx);
            session.continue_program(thread, cx);
            // Simulate a fast target. Its exception is delivered on the foreground
            // thread while the response task is still queued.
            session.handle_dap_event(stop("exception"), cx);
        });
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.thread_status(thread), ThreadStatus::Stopped);
            assert_eq!(session.pause_reason(), Some(&StoppedEventReason::Exception));
        });
        session.update(cx, |session, cx| {
            session.step_over(thread, dap::SteppingGranularity::Line, cx);
            session.handle_dap_event(stop("step"), cx);
            session.breakpoint_store.update(cx, |store, cx| {
                store.set_active_position(
                    crate::debugger::breakpoint_store::ActiveStackFrame {
                        session_id: session.session_id(),
                        thread_id: thread,
                        stack_frame_id: 55,
                        path: file.into(),
                        position,
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
        session.read_with(cx, |session, cx| {
            assert_eq!(session.thread_status(thread), ThreadStatus::Stopped);
            assert_eq!(
                session
                    .breakpoint_store
                    .read(cx)
                    .active_position()
                    .map(|frame| frame.stack_frame_id),
                Some(55)
            );
        });
        session.update(cx, |session, cx| session.shutdown(cx)).await;
    }

    #[gpui::test]
    async fn dap_handshake_launch_rejects_retrust(cx: &mut TestAppContext) {
        check_handshake("launch", Change::Retrust, cx).await;
    }

    #[gpui::test]
    async fn dap_handshake_attach_rejects_removed_root(cx: &mut TestAppContext) {
        check_handshake("attach", Change::RemoveRoot, cx).await;
    }

    #[gpui::test]
    async fn dap_handshake_rechecks_selection_after_initialize(cx: &mut TestAppContext) {
        check_handshake("attach", Change::Selection, cx).await;
    }

    #[gpui::test]
    async fn dap_handshake_invalid_child_does_not_stop_its_parent(cx: &mut TestAppContext) {
        check_handshake("launch", Change::ChildSelection, cx).await;
    }

    #[gpui::test]
    async fn dap_handshake_allows_current_launch(cx: &mut TestAppContext) {
        check_handshake("launch", Change::None, cx).await;
    }

    #[gpui::test]
    async fn dap_handshake_allows_current_attach(cx: &mut TestAppContext) {
        check_handshake("attach", Change::None, cx).await;
    }
}
