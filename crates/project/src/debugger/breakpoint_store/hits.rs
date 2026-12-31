use super::{
    BreakpointSessionState, BreakpointStore, BreakpointStoreEvent, BreakpointUpdatedReason,
    SourceBreakpoint, ThreadId, delivery,
};
use collections::{HashMap, HashSet};
use dap::client::SessionId;
use gpui::{App, Context};
use std::{path::Path, sync::Arc};

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingHit {
    pub session: SessionId,
    pub thread: Option<ThreadId>,
}

pub(in crate::debugger) struct StopTargets {
    session: SessionId,
    thread: Option<ThreadId>,
    needs_frame: bool,
    markers: Vec<Marker>,
}

struct Marker {
    path: Arc<Path>,
    identity: Arc<()>,
    submission: Arc<()>,
    state: BreakpointSessionState,
}

impl StopTargets {
    pub(in crate::debugger) fn needs_frame(&self) -> bool {
        self.needs_frame
    }
}

impl BreakpointStore {
    pub(in crate::debugger) fn stop_targets(
        &self,
        session: SessionId,
        event: &dap::StoppedEvent,
        run_to: Option<&SourceBreakpoint>,
        cx: &App,
    ) -> Option<StopTargets> {
        if !matches!(event.reason, dap::StoppedEventReason::Breakpoint)
            || !self.supports_temporary_breakpoints()
        {
            return None;
        }
        let thread = event.thread_id.map(ThreadId);
        let needs_frame = event.hit_breakpoint_ids.is_none();
        if needs_frame && thread.is_none() {
            return None;
        }
        let mut ids = HashSet::default();
        if let Some(received) = &event.hit_breakpoint_ids {
            for id in received {
                if !ids.insert(u64::try_from(*id).ok()?) {
                    return None;
                }
            }
            if ids.is_empty() {
                return None;
            }
        }
        let mut markers = Vec::new();
        for (path, file) in &self.breakpoints {
            let Some(submission) = file.submissions.get(&session) else {
                continue;
            };
            if !file
                .breakpoints
                .iter()
                .any(|entry| entry.bp.bp.state.is_temporary())
                || !self.can_set_temporary_breakpoint(&file.buffer, cx)
            {
                continue;
            }
            // Multiple requested lines may be relocated onto one executable
            // line. A stack frame cannot identify which condition fired.
            let mut counts = HashMap::<u32, usize>::default();
            if needs_frame {
                for entry in &file.breakpoints {
                    if let Some(row) = entry
                        .session_state
                        .get(&session)
                        .and_then(|state| state.row)
                    {
                        *counts.entry(row).or_default() += 1;
                    }
                }
            }
            for entry in &file.breakpoints {
                let Some(state) = entry.session_state.get(&session).copied() else {
                    continue;
                };
                let point = &entry.bp.bp;
                if !state.verified
                    || !point.state.is_temporary()
                    || point.is_disabled()
                    || point.message.is_some()
                    || entry.pending_hit.is_some()
                {
                    continue;
                }
                if needs_frame {
                    let Some(row) = state.row else { continue };
                    if counts.get(&row) != Some(&1)
                        || run_to.is_some_and(|target| {
                            target.path == *path
                                && (target.row == row
                                    || self.run_to_row(session, path) == Some(row))
                        })
                    {
                        continue;
                    }
                } else {
                    let Some(id) = state.id else { continue };
                    if !ids.contains(&id) || !self.owns_adapter_id(session, id, &entry.identity) {
                        continue;
                    }
                }
                markers.push(Marker {
                    path: path.clone(),
                    identity: entry.identity.clone(),
                    submission: submission.clone(),
                    state,
                });
            }
        }
        (!markers.is_empty()).then_some(StopTargets {
            session,
            thread,
            needs_frame,
            markers,
        })
    }

    pub(in crate::debugger) fn mark_temporary_hits(
        &mut self,
        mut targets: StopTargets,
        frame: Option<&dap::StackFrame>,
        cx: &mut Context<Self>,
    ) -> Vec<Arc<Path>> {
        if !self.supports_temporary_breakpoints() {
            return Vec::new();
        }
        if targets.needs_frame {
            let Some(frame) = frame.filter(|frame| {
                frame.presentation_hint != Some(dap::StackFramePresentationHint::Label)
            }) else {
                return Vec::new();
            };
            let Some(source) = frame.source.as_ref().filter(|source| source.path.is_some()) else {
                return Vec::new();
            };
            let Some(row) = frame
                .line
                .checked_sub(1)
                .and_then(|line| u32::try_from(line).ok())
            else {
                return Vec::new();
            };
            targets.markers.retain(|marker| {
                marker.state.row == Some(row) && delivery::matches_source(&marker.path, source)
            });
            if targets.markers.len() != 1 {
                return Vec::new();
            }
        }
        let session = targets.session;
        let mut changed = Vec::new();
        for marker in targets.markers {
            if !targets.needs_frame
                && !marker
                    .state
                    .id
                    .is_some_and(|id| self.owns_adapter_id(session, id, &marker.identity))
            {
                continue;
            }
            let Some(file) = self.breakpoints.get(&marker.path) else {
                continue;
            };
            if !self.can_set_temporary_breakpoint(&file.buffer, cx)
                || file
                    .submissions
                    .get(&session)
                    .is_none_or(|request| !Arc::ptr_eq(&marker.submission, request))
            {
                continue;
            }
            if targets.needs_frame
                && file
                    .breakpoints
                    .iter()
                    .filter(|item| {
                        item.session_state
                            .get(&session)
                            .is_some_and(|state| state.row == marker.state.row)
                    })
                    .count()
                    != 1
            {
                continue;
            }
            let Some(entry) = self.breakpoints.get_mut(&marker.path).and_then(|file| {
                file.breakpoints
                    .iter_mut()
                    .find(|entry| Arc::ptr_eq(&entry.identity, &marker.identity))
            }) else {
                continue;
            };
            if entry.pending_hit.is_some()
                || entry.session_state.get(&session) != Some(&marker.state)
            {
                continue;
            }
            entry.pending_hit = Some(PendingHit {
                session,
                thread: targets.thread,
            });
            if !changed.contains(&marker.path) {
                changed.push(marker.path);
            }
        }
        for path in &changed {
            // The triggering session awaits its own replacement before it
            // resumes. Other sessions share the same workspace marker.
            cx.emit(BreakpointStoreEvent::BreakpointsUpdated(
                path.clone(),
                BreakpointUpdatedReason::TemporaryHit(session),
            ));
        }
        if !changed.is_empty() {
            cx.notify();
        }
        changed
    }

    pub(in crate::debugger) fn retire_temporary_hits(
        &mut self,
        session: SessionId,
        thread: Option<ThreadId>,
        cx: &mut Context<Self>,
    ) {
        let mut removed = false;
        self.breakpoints.retain(|_, file| {
            file.breakpoints.retain(|entry| {
                let matches = entry.pending_hit.is_some_and(|hit| {
                    hit.session == session
                        && (thread.is_none() || hit.thread.is_none() || hit.thread == thread)
                });
                removed |= matches;
                !matches
            });
            !file.breakpoints.is_empty()
        });
        if removed {
            cx.notify();
        }
    }
}
