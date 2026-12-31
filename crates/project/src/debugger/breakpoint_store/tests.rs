use super::*;
use crate::{FakeFs, Project};
use gpui::TestAppContext;
use serde_json::json;
use util::path;

struct Fixture {
    project: Entity<Project>,
    store: Entity<BreakpointStore>,
    file: Arc<Path>,
    buffer: Entity<Buffer>,
}

impl Fixture {
    async fn new(cx: &mut TestAppContext) -> Self {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/app"),
            json!({"src":{"other.java":"other","run.java":"one\ntwo\nthree\nfour\nfive\nsix\n"}}),
        )
        .await;
        let project = Project::test(fs, [path!("/app").as_ref()], cx).await;
        let file: Arc<Path> = Arc::from(Path::new(path!("/app/src/run.java")));
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(file.as_ref(), cx)
            })
            .await
            .expect("test buffer");
        let store = project.read_with(cx, |project, _| project.breakpoint_store());
        Self {
            project,
            store,
            file,
            buffer,
        }
    }

    fn point(&self, row: u32, cx: &TestAppContext) -> BreakpointWithPosition {
        BreakpointWithPosition {
            position: self
                .buffer
                .read_with(cx, |buffer, _| buffer.anchor_after(Point::new(row, 0))),
            bp: Breakpoint::new_standard(),
        }
    }

    fn edit(
        &self,
        point: BreakpointWithPosition,
        operation: BreakpointEditAction,
        cx: &mut TestAppContext,
    ) {
        self.store.update(cx, |store, cx| {
            store.toggle_breakpoint(self.buffer.clone(), point, operation, cx)
        })
    }
}

#[gpui::test]
async fn old_breakpoint_response_does_not_rebind_an_identical_replacement(cx: &mut TestAppContext) {
    let test = Fixture::new(cx).await;
    let point = test.point(1, cx);
    test.edit(point.clone(), BreakpointEditAction::Toggle, cx);
    let first = test.store.update(cx, |store, cx| {
        store
            .prepare_submission(SessionId(1), test.file.clone(), false, cx)
            .0
    });
    test.edit(point.clone(), BreakpointEditAction::Toggle, cx);
    test.edit(point, BreakpointEditAction::Toggle, cx);
    test.store.update(cx, |store, cx| {
        store.finish_submission(first, vec![response(Some(27), 2)], cx);
        let file = store.breakpoints.get(&test.file).expect("replacement");
        assert_eq!(file.breakpoints.len(), 1);
        assert!(
            file.breakpoints
                .first()
                .expect("replacement")
                .session_state
                .is_empty()
        );
    });
}

fn response(id: Option<u64>, line: u64) -> dap::Breakpoint {
    serde_json::from_value(json!({"id":id,"line":line,"verified":true})).expect("DAP breakpoint")
}

#[gpui::test]
async fn breakpoint_delivery_is_scoped_to_the_latest_file_and_session(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(0, cx), BreakpointEditAction::Toggle, cx);
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::InvertState, cx);
    fixture.edit(fixture.point(2, cx), BreakpointEditAction::Toggle, cx);
    let path = &fixture.file;
    let one = SessionId(1);
    let two = SessionId(2);
    fixture.store.update(cx, |store, cx| {
        let (older, points) = store.prepare_submission(one, path.clone(), false, cx);
        assert_eq!(
            points.iter().map(|point| point.line).collect::<Vec<_>>(),
            [1, 3]
        );
        let (newer, _) = store.prepare_submission(one, path.clone(), false, cx);
        let (other, _) = store.prepare_submission(two, path.clone(), false, cx);
        store.finish_submission(newer, vec![response(Some(10), 2), response(None, 4)], cx);
        store.finish_submission(
            other,
            vec![response(Some(10), 1), response(Some(11), 3)],
            cx,
        );
        store.finish_submission(older, vec![response(Some(5), 1), response(Some(6), 3)], cx);
        let state = |store: &BreakpointStore, index: usize, session| {
            store
                .breakpoints
                .get(path)
                .expect("file")
                .breakpoints
                .get(index)
                .expect("entry")
                .session_state
                .get(&session)
                .copied()
        };
        assert_eq!(state(store, 0, one).expect("accepted").id, Some(10));
        assert_eq!(state(store, 0, one).expect("relocated").row, Some(1));
        assert_eq!(state(store, 1, one), None);
        assert_eq!(state(store, 2, one).expect("unidentified").row, Some(3));
        assert_eq!(
            state(store, 0, two).expect("independent session").row,
            Some(0)
        );
        store.update_session_breakpoint(
            one,
            dap::BreakpointEventReason::Removed,
            response(Some(10), 2),
            cx,
        );
        assert!(!state(store, 0, one).expect("removed").verified);
        assert!(state(store, 0, two).expect("other session").verified);
        let (stale, _) = store.prepare_submission(one, path.clone(), false, cx);
        let (_, muted) = store.prepare_submission(one, path.clone(), true, cx);
        assert!(muted.is_empty());
        store.finish_submission(stale, vec![response(Some(7), 1), response(Some(8), 3)], cx);
        assert_eq!(state(store, 0, one), None);
        store.forget_session(two, cx);
        assert_eq!(state(store, 0, two), None);
    });
}
#[gpui::test]
async fn breakpoint_reply_after_edit_or_file_replacement_is_stale(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(0, cx), BreakpointEditAction::Toggle, cx);
    let session = SessionId(3);
    let path = fixture.file.clone();
    let pending = fixture.store.update(cx, |store, cx| {
        store.prepare_submission(session, path.clone(), false, cx).0
    });
    fixture.buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "changed\n")], None, cx)
    });
    fixture.store.update(cx, |store, cx| {
        store.finish_submission(pending, vec![response(Some(5), 1)], cx);
        let states = |store: &BreakpointStore| {
            store
                .breakpoints
                .get(&path)
                .expect("file")
                .breakpoints
                .first()
                .expect("point")
                .session_state
                .get(&session)
                .copied()
        };
        assert_eq!(states(store), None);
        let (pending, _) = store.prepare_submission(session, path.clone(), false, cx);
        store.finish_submission(pending, vec![], cx);
        assert_eq!(states(store), None);
        let (pending, _) = store.prepare_submission(session, path.clone(), false, cx);
        let mut other = response(Some(6), 2);
        other.source = Some(
            serde_json::from_value(json!({"path":path!("/other/run.java")}))
                .expect("different path"),
        );
        store.finish_submission(pending, vec![other], cx);
        assert!(!states(store).expect("unverified").verified);
        store.update_session_breakpoint(
            session,
            dap::BreakpointEventReason::Changed,
            response(Some(6), 2),
            cx,
        );
        assert!(!states(store).expect("unverified").verified);
    });
}

#[gpui::test]
async fn breakpoint_reused_adapter_ids_cannot_deliver_an_obsolete_event(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let session = SessionId(5);
    let old = fixture.point(1, cx);
    fixture.edit(old.clone(), BreakpointEditAction::Toggle, cx);
    let acknowledge = |line, cx: &mut TestAppContext| {
        fixture.store.update(cx, |store, cx| {
            let (batch, _) = store.prepare_submission(session, fixture.file.clone(), false, cx);
            store.finish_submission(batch, vec![response(Some(27), line)], cx);
        });
    };
    acknowledge(2, cx);
    fixture.edit(old, BreakpointEditAction::Toggle, cx);
    fixture.edit(fixture.point(4, cx), BreakpointEditAction::Toggle, cx);
    acknowledge(5, cx);
    fixture.store.update(cx, |store, cx| {
        let mut removed = response(Some(27), 2);
        removed.source =
            Some(serde_json::from_value(json!({"path":fixture.file})).expect("same file"));
        store.update_session_breakpoint(session, dap::BreakpointEventReason::Removed, removed, cx);
        let entry = store
            .breakpoints
            .get(&fixture.file)
            .expect("file")
            .breakpoints
            .first()
            .expect("new row");
        let state = entry.session_state.get(&session).expect("current state");
        assert_eq!(state.id, Some(27));
        assert!(state.verified);
        assert_eq!(state.row, Some(4));
        let mut delayed = response(Some(27), 2);
        delayed.verified = false;
        store.update_session_breakpoint(session, dap::BreakpointEventReason::Changed, delayed, cx);
        assert!(
            store
                .breakpoints
                .get(&fixture.file)
                .expect("new file")
                .breakpoints
                .first()
                .expect("new breakpoint")
                .session_state
                .get(&session)
                .expect("current state")
                .verified
        );
    });
}

#[gpui::test]
async fn breakpoint_reused_adapter_id_without_a_source_is_ambiguous_across_files(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let session = SessionId(8);
    let second: Arc<Path> = Arc::from(Path::new(path!("/app/src/other.java")));
    let other = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer(second.as_ref(), cx)
        })
        .await
        .expect("second file");
    let first = fixture.point(0, cx);
    fixture.edit(first.clone(), BreakpointEditAction::Toggle, cx);
    fixture.store.update(cx, |store, cx| {
        let (batch, _) = store.prepare_submission(session, fixture.file.clone(), false, cx);
        store.finish_submission(batch, vec![response(Some(71), 1)], cx);
        store.toggle_breakpoint(
            fixture.buffer.clone(),
            first,
            BreakpointEditAction::Toggle,
            cx,
        );
        let position = other.read(cx).anchor_after(Point::new(0, 0));
        store.toggle_breakpoint(
            other,
            BreakpointWithPosition {
                position,
                bp: Breakpoint::new_standard(),
            },
            BreakpointEditAction::Toggle,
            cx,
        );
        let (batch, _) = store.prepare_submission(session, second.clone(), false, cx);
        store.finish_submission(batch, vec![response(Some(71), 1)], cx);
        store.update_session_breakpoint(
            session,
            dap::BreakpointEventReason::Removed,
            response(Some(71), 1),
            cx,
        );
        let state = store
            .breakpoints
            .get(&second)
            .expect("second file")
            .breakpoints
            .first()
            .expect("active breakpoint")
            .session_state
            .get(&session)
            .expect("lookup");
        assert_eq!(state.id, Some(71));
        assert!(state.verified);
    });
}

type Sent = Arc<parking_lot::Mutex<Vec<(String, Vec<u64>)>>>;

impl Fixture {
    #[expect(
        clippy::result_large_err,
        reason = "DAP test handlers return the protocol error by value"
    )]
    async fn start(
        &self,
        cx: &mut TestAppContext,
    ) -> (Entity<crate::debugger::session::Session>, Sent) {
        use dap::{DapRegistry, FakeAdapter, adapters::DebugTaskDefinition};
        cx.update(|cx| DapRegistry::global(cx).add_adapter(Arc::new(FakeAdapter::new())));
        let sent = Sent::default();
        let _intercept = crate::debugger::test::intercept_debug_sessions(cx, {
            let sent = sent.clone();
            move |client| {
                let sent = sent.clone();
                client.on_request::<dap::requests::SetBreakpoints, _>(move |_, args| {
                    let lines = args
                        .breakpoints
                        .unwrap_or_default()
                        .into_iter()
                        .map(|bp| bp.line)
                        .collect::<Vec<_>>();
                    let breakpoints = lines
                        .iter()
                        .map(|line| response(Some(*line), *line))
                        .collect();
                    sent.lock()
                        .push((args.source.path.expect("local path"), lines));
                    Ok(dap::SetBreakpointsResponse { breakpoints })
                });
                client.on_request::<dap::requests::Continue, _>(|_, _| {
                    Ok(dap::ContinueResponse {
                        all_threads_continued: Some(true),
                    })
                });
            }
        });
        let (store, root) = self.project.read_with(cx, |project, cx| {
            (
                project.dap_store(),
                project.visible_worktrees(cx).next().expect("root"),
            )
        });
        let definition = DebugTaskDefinition {
            label: "Breakpoints".into(),
            adapter: FakeAdapter::ADAPTER_NAME.into(),
            config: json!({"request":"launch"}),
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
            .expect("started");
        cx.run_until_parked();
        (session, sent)
    }
}

fn stopped() -> Box<dap::messages::Events> {
    Box::new(dap::messages::Events::Stopped(dap::StoppedEvent {
        reason: dap::StoppedEventReason::Breakpoint,
        description: None,
        thread_id: Some(1),
        preserve_focus_hint: None,
        text: None,
        all_threads_stopped: Some(true),
        hit_breakpoint_ids: None,
    }))
}

#[gpui::test]
async fn breakpoint_mute_keeps_only_run_to_position_until_stop(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let (session, sent) = fixture.start(cx).await;
    session.update(cx, |session, cx| session.handle_dap_event(stopped(), cx));
    assert!(
        session
            .update(cx, |session, cx| session.set_ignore_breakpoints(true, cx))
            .await
            .is_empty()
    );
    session.update(cx, |session, cx| {
        session.run_to_position(
            SourceBreakpoint {
                path: fixture.file.clone(),
                row: 4,
                condition: None,
                hit_condition: None,
                message: None,
                state: BreakpointState::Enabled,
            },
            ThreadId(1),
            cx,
        )
    });
    cx.run_until_parked();
    session.update(cx, |session, cx| session.handle_dap_event(stopped(), cx));
    cx.run_until_parked();
    assert!(
        session
            .update(cx, |session, cx| session.set_ignore_breakpoints(false, cx))
            .await
            .is_empty()
    );
    let expected = [vec![2], vec![], vec![5], vec![], vec![2]];
    assert_eq!(
        sent.lock()
            .iter()
            .map(|(_, lines)| lines.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[gpui::test]
async fn breakpoint_rename_and_delete_clear_old_source_and_resend_new_path(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let (_session, sent) = fixture.start(cx).await;
    let renamed = Path::new(path!("/app/src/renamed.java"));
    let fs = fixture
        .project
        .read_with(cx, |project, _| project.fs().clone());
    fs.rename(fixture.file.as_ref(), renamed, Default::default())
        .await
        .expect("rename source");
    cx.run_until_parked();
    fs.remove_file(renamed, Default::default())
        .await
        .expect("delete source");
    cx.run_until_parked();
    let calls = sent.lock();
    let sent_for = |file: &Path| {
        calls
            .iter()
            .filter(|(path, _)| Path::new(path) == file)
            .map(|(_, lines)| lines.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(sent_for(&fixture.file), [vec![2], vec![]]);
    assert_eq!(sent_for(renamed), [vec![2], vec![]]);
}

async fn late_reply(revoke: bool, cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let (session, sent) = fixture.start(cx).await;
    let id = session.read_with(cx, |session, _| session.session_id());
    let (submission, _) = fixture.store.update(cx, |store, cx| {
        store.prepare_submission(id, fixture.file.clone(), false, cx)
    });
    session.update(cx, |session, cx| {
        if revoke {
            session.revoke_workspace_access(cx)
        } else {
            session.record_process_exit(0, cx)
        }
    });
    fixture.store.update(cx, |store, cx| {
        store.finish_submission(submission, vec![response(Some(7), 2)], cx);
        assert!(
            store
                .breakpoints
                .get(&fixture.file)
                .expect("file")
                .breakpoints
                .first()
                .expect("entry")
                .session_state
                .is_empty()
        );
    });
    fixture.edit(fixture.point(3, cx), BreakpointEditAction::Toggle, cx);
    cx.run_until_parked();
    assert_eq!(sent.lock().len(), 1);
}

#[gpui::test]
async fn breakpoint_reply_after_workspace_revocation_is_stale(cx: &mut TestAppContext) {
    late_reply(true, cx).await;
}

#[gpui::test]
async fn breakpoint_reply_after_process_exit_is_stale(cx: &mut TestAppContext) {
    late_reply(false, cx).await;
}

#[gpui::test]
async fn breakpoint_changes_from_an_unchanged_resubmission_are_allowed(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let session = SessionId(9);
    fixture.store.update(cx, |store, cx| {
        for _ in 0..2 {
            let (batch, _) = store.prepare_submission(session, fixture.file.clone(), false, cx);
            let mut reply = response(Some(9), 2);
            reply.verified = false;
            store.finish_submission(batch, vec![reply], cx);
        }
        store.update_session_breakpoint(
            session,
            dap::BreakpointEventReason::Changed,
            response(Some(9), 3),
            cx,
        );
        let state = store
            .breakpoints
            .get(&fixture.file)
            .expect("file")
            .breakpoints
            .first()
            .expect("marker")
            .session_state
            .get(&session)
            .expect("state");
        assert_eq!(state.row, Some(2));
        assert!(state.verified);
    });
}

#[gpui::test]
async fn breakpoint_burst_leaves_the_adapter_with_the_last_requested_set(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let (_session, sent) = fixture.start(cx).await;
    for pass in 0..8 {
        for row in 0..6 {
            fixture.edit(fixture.point(row, cx), BreakpointEditAction::Toggle, cx);
        }
        cx.run_until_parked();
        let expected = if pass % 2 == 0 {
            vec![1, 2, 3, 4, 5, 6]
        } else {
            vec![]
        };
        assert_eq!(
            sent.lock().last().expect("request").1,
            expected,
            "batch {pass}"
        );
    }
}

#[gpui::test]
async fn breakpoint_mute_before_start_never_submits_regular_rows(cx: &mut TestAppContext) {
    use crate::debugger::session::Session;
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let _mute = cx.update(|cx| {
        cx.observe_new::<Session>(|session, _, cx| {
            session.set_ignore_breakpoints(true, cx).detach();
        })
    });
    let (session, sent) = fixture.start(cx).await;
    assert!(session.read_with(cx, |session, _| session.ignore_breakpoints()));
    assert!(sent.lock().iter().all(|(_, lines)| lines.is_empty()));
    assert!(
        session
            .update(cx, |session, cx| session.set_ignore_breakpoints(false, cx))
            .await
            .is_empty()
    );
    assert_eq!(sent.lock().last().expect("received").1, [2]);
}

#[gpui::test]
async fn run_to_position_rejected_by_adapter_keeps_the_program_paused(cx: &mut TestAppContext) {
    use crate::debugger::session::ThreadStatus;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let (session, _sent) = fixture.start(cx).await;
    let client = session.read_with(cx, |session, _| session.adapter_client().expect("adapter"));
    let resumes = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    #[expect(
        clippy::result_large_err,
        reason = "DAP callbacks return the protocol error by value"
    )]
    {
        client.on_request::<dap::requests::SetBreakpoints, _>({
            let requests = requests.clone();
            move |_, args| {
                let lines = args
                    .breakpoints
                    .unwrap_or_default()
                    .into_iter()
                    .map(|point| point.line)
                    .collect::<Vec<_>>();
                let breakpoints = lines
                    .iter()
                    .map(|&line| {
                        let mut point = response(Some(line), line);
                        if line == 5 {
                            point.verified = false;
                        }
                        point
                    })
                    .collect();
                requests.lock().push(lines);
                Ok(dap::SetBreakpointsResponse { breakpoints })
            }
        });
        client.on_request::<dap::requests::Continue, _>({
            let resumes = resumes.clone();
            move |_, _| {
                resumes.fetch_add(1, Ordering::SeqCst);
                Ok(dap::ContinueResponse {
                    all_threads_continued: Some(true),
                })
            }
        });
    }
    session.update(cx, |session, cx| {
        session.handle_dap_event(stopped(), cx);
        session.run_to_position(
            SourceBreakpoint {
                path: fixture.file.clone(),
                row: 4,
                condition: None,
                hit_condition: None,
                message: None,
                state: BreakpointState::Enabled,
            },
            ThreadId(1),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(resumes.load(Ordering::SeqCst), 0);
    assert_eq!(*requests.lock(), [vec![2, 5], vec![2]]);
    session.read_with(cx, |session, _| {
        assert_eq!(session.thread_status(ThreadId(1)), ThreadStatus::Stopped);
        assert!(
            session
                .output(Default::default())
                .0
                .any(|event| event.output.contains("Run to Cursor"))
        );
    });
}

#[gpui::test]
async fn breakpoint_reinstallation_rejects_removed_events_for_the_previous_installation(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let point = fixture.point(1, cx);
    fixture.edit(point.clone(), BreakpointEditAction::Toggle, cx);
    let acknowledge = |session, muted, cx: &mut TestAppContext| {
        fixture.store.update(cx, |store, cx| {
            let (batch, points) =
                store.prepare_submission(session, fixture.file.clone(), muted, cx);
            let reply = points.into_iter().map(|_| response(Some(27), 2)).collect();
            store.finish_submission(batch, reply, cx);
        });
    };
    let check = |session, cx: &mut TestAppContext| {
        acknowledge(session, false, cx);
        fixture.store.update(cx, |store, cx| {
            store.update_session_breakpoint(
                session,
                dap::BreakpointEventReason::Removed,
                response(Some(27), 2),
                cx,
            );
            let state = store
                .breakpoints
                .get(&fixture.file)
                .expect("file")
                .breakpoints
                .first()
                .expect("marker")
                .session_state
                .get(&session)
                .expect("state");
            assert!(state.verified, "session {session:?}");
        });
    };
    let first = SessionId(1);
    acknowledge(first, false, cx);
    acknowledge(first, true, cx);
    check(first, cx);
    let second = SessionId(2);
    acknowledge(second, false, cx);
    fixture.edit(point.clone(), BreakpointEditAction::InvertState, cx);
    acknowledge(second, false, cx);
    let mut disabled = point.clone();
    disabled.bp.state = BreakpointState::Disabled;
    fixture.edit(disabled, BreakpointEditAction::InvertState, cx);
    check(second, cx);
    let third = SessionId(3);
    acknowledge(third, false, cx);
    fixture.edit(
        point,
        BreakpointEditAction::EditCondition("i == 3".into()),
        cx,
    );
    check(third, cx);
}

#[gpui::test]
async fn run_to_position_can_reissue_the_same_target_at_a_later_pause(cx: &mut TestAppContext) {
    use crate::debugger::session::ThreadStatus;
    let fixture = Fixture::new(cx).await;
    fixture.edit(fixture.point(1, cx), BreakpointEditAction::Toggle, cx);
    let (session, sent) = fixture.start(cx).await;
    let target = SourceBreakpoint {
        path: fixture.file.clone(),
        row: 4,
        condition: None,
        hit_condition: None,
        message: None,
        state: BreakpointState::Enabled,
    };
    session.update(cx, |session, cx| {
        // Both operations are dispatched before the DAP has acknowledged
        // the first one. Only the second pause owns the resulting target.
        for _ in 0..2 {
            session.handle_dap_event(stopped(), cx);
            session.run_to_position(target.clone(), ThreadId(1), cx);
        }
    });
    cx.run_until_parked();
    assert_eq!(sent.lock().last().expect("latest request").1, [2, 5]);
    assert_eq!(
        session.read_with(cx, |session, _| session.thread_status(ThreadId(1))),
        ThreadStatus::Running
    );
}

#[gpui::test]
async fn temporary_breakpoint_toggle_protects_regular_disabled_and_conditional_rows(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new(cx).await;
    let regular = fixture.point(0, cx);
    let mut disabled = fixture.point(1, cx);
    disabled.bp.state = BreakpointState::Disabled;
    let mut conditional = fixture.point(2, cx);
    conditional.bp.condition = Some("round == 2".into());
    conditional.bp.hit_condition = Some("3".into());
    let mut log = fixture.point(3, cx);
    log.bp = Breakpoint::new_log("round");
    let original = vec![regular, disabled, conditional, log];
    for point in &original {
        fixture.edit(point.clone(), BreakpointEditAction::Toggle, cx);
        fixture.edit(point.clone(), BreakpointEditAction::ToggleTemporary, cx);
    }
    let snapshot = |cx: &TestAppContext| {
        fixture
            .store
            .read_with(cx, |store, _| store.breakpoints_from_path(&fixture.file))
    };
    assert_eq!(snapshot(cx), original);
    let point = fixture.point(4, cx);
    fixture.edit(point.clone(), BreakpointEditAction::ToggleTemporary, cx);
    let added = snapshot(cx).last().expect("temporary breakpoint").clone();
    assert!(added.bp.state.is_temporary() && added.bp.is_enabled());
    assert!(
        added
            .bp
            .to_proto(&fixture.file, &added.position, &HashMap::default())
            .is_none()
    );
    fixture.edit(added, BreakpointEditAction::InvertState, cx);
    let muted = snapshot(cx)
        .last()
        .expect("disabled temporary breakpoint")
        .clone();
    assert!(muted.bp.state.is_temporary() && muted.bp.is_disabled());
    fixture.edit(muted, BreakpointEditAction::InvertState, cx);
    fixture.edit(
        point.clone(),
        BreakpointEditAction::EditCondition("round == 1".into()),
        cx,
    );
    let restored = snapshot(cx).last().expect("restored temporary").clone();
    assert!(restored.bp.state.is_temporary() && restored.bp.is_enabled());
    assert_eq!(restored.bp.condition.as_deref(), Some("round == 1"));
    fixture.edit(point, BreakpointEditAction::ToggleTemporary, cx);
    assert_eq!(snapshot(cx), original);
}

#[gpui::test]
async fn clearing_temporary_breakpoint_conditions_reinstalls_the_marker(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let session = SessionId(1);
    let original = fixture.point(1, cx);
    fixture.edit(original, BreakpointEditAction::ToggleTemporary, cx);
    let current = |cx: &TestAppContext| {
        fixture.store.read_with(cx, |store, _| {
            store
                .breakpoints_from_path(&fixture.file)
                .into_iter()
                .next()
                .expect("entry")
        })
    };
    for (id, edit, clear) in [
        (
            27,
            BreakpointEditAction::EditCondition("i > 0".into()),
            BreakpointEditAction::EditCondition("".into()),
        ),
        (
            28,
            BreakpointEditAction::EditHitCondition("3".into()),
            BreakpointEditAction::EditHitCondition("".into()),
        ),
    ] {
        for operation in [edit, clear] {
            fixture.edit(current(cx), operation, cx);
            fixture.store.update(cx, |store, cx| {
                let (batch, _) = store.prepare_submission(session, fixture.file.clone(), false, cx);
                store.finish_submission(batch, vec![response(Some(id), 2)], cx);
            });
        }
        fixture.store.update(cx, |store, cx| {
            store.update_session_breakpoint(
                session,
                dap::BreakpointEventReason::Removed,
                response(Some(id), 2),
                cx,
            );
            let marker = store
                .breakpoints
                .get(&fixture.file)
                .expect("path")
                .breakpoints
                .first()
                .expect("marker");
            assert!(marker.bp.bp.state.is_temporary());
            assert!(marker.bp.bp.hit_condition.is_none() && marker.bp.bp.condition.is_none());
            assert!(
                marker
                    .session_state
                    .get(&session)
                    .expect("reinstalled")
                    .verified
            );
        });
    }
}

#[gpui::test]
async fn temporary_breakpoint_restore_rechecks_file_after_async_open(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx).await;
    let points = [
        (1, BreakpointState::Enabled),
        (2, BreakpointState::Temporary { enabled: true }),
    ]
    .into_iter()
    .map(|(row, state)| SourceBreakpoint {
        row,
        path: fixture.file.clone(),
        message: None,
        condition: None,
        hit_condition: None,
        state,
    })
    .collect::<Vec<_>>();
    let restore = fixture.store.update(cx, |store, cx| {
        store.with_serialized_breakpoints(BTreeMap::from([(fixture.file.clone(), points)]), cx)
    });
    fixture.buffer.update(cx, |buffer, cx| {
        let mut file = worktree::File::from_dyn(buffer.file())
            .expect("file handle")
            .clone();
        file.is_private = true;
        buffer.file_updated(Arc::new(file), cx);
    });
    restore.await.expect("restored breakpoints");
    fixture.store.read_with(cx, |store, cx| {
        assert!(!store.can_set_temporary_breakpoint(&fixture.buffer, cx));
        let restored = store.source_breakpoints_from_path(&fixture.file, cx);
        assert_eq!(restored.iter().map(|bp| bp.row).collect::<Vec<_>>(), [1]);
    });
}
