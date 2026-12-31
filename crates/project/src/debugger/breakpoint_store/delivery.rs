use super::{BreakpointSessionState, BreakpointStore, SourceBreakpoint};
use crate::debugger::dap_command::{LocalDapCommand, SetBreakpoints};
use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use dap::client::{DebugAdapterClient, SessionId};
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext, AsyncApp, Context, Task, WeakEntity};
use std::{
    path::Path,
    sync::{Arc, Weak},
    time::Duration,
};
use text::Point;

/// A setBreakpoints response is positional and can arrive after a newer
/// request for the same source, even after removing and re-adding the same row.
pub(in crate::debugger) struct Submission {
    path: Arc<Path>,
    session: SessionId,
    request: Arc<()>,
    document: Option<clock::Global>,
    entries: Vec<(usize, Binding)>,
}

// An unsolicited event has no request sequence. A recycled ID alone cannot
// identify which generation of the breakpoint the adapter is referring to.
struct Binding {
    path: Arc<Path>,
    marker: Weak<()>,
    activation: Weak<()>,
    row: u32,
}

impl Binding {
    fn same_marker(&self, other: &Self) -> bool {
        self.marker.ptr_eq(&other.marker)
            && self.activation.ptr_eq(&other.activation)
            && self.path == other.path
            && self.row == other.row
    }
}

pub(super) fn matches_source(expected: &Path, source: &dap::Source) -> bool {
    let Some(raw) = source.path.as_deref() else {
        return source.source_reference.unwrap_or(0) == 0;
    };
    Path::new(raw) == expected
        || crate::java_project::parse_java_uri(raw)
            .and_then(|uri| uri.to_file_path().ok())
            .is_some_and(|file| file == expected)
}

#[derive(Default)]
pub(super) struct AdapterState {
    activation: Arc<()>,
    run_to: Option<(Arc<Path>, u32)>,
    ids: HashMap<u64, Option<Binding>>,
    pending: HashMap<Arc<Path>, SourceQueue>,
}

// setBreakpoints replaces the whole file. Parallel sends can leave an
// adapter with an older set even when we ignore the stale response locally.
struct SourceQueue {
    latest: Option<(Submission, SetBreakpoints)>,
    completion: Shared<Task<Result<(), Arc<str>>>>,
}

impl BreakpointStore {
    pub(in crate::debugger) fn submit_breakpoints(
        &mut self,
        submission: Submission,
        mut command: SetBreakpoints,
        client: Arc<DebugAdapterClient>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session = submission.session;
        let path = submission.path.clone();
        let pending = &mut self.adapters.entry(session).or_default().pending;
        let completion = if let Some(queue) = pending.get_mut(&path) {
            if queue
                .latest
                .as_ref()
                .is_some_and(|(_, previous)| previous.source_modified == Some(true))
            {
                command.source_modified = Some(true);
            }
            queue.latest = Some((submission, command));
            queue.completion.clone()
        } else {
            let source = path.clone();
            let completion = cx
                .spawn(async move |store, cx| {
                    Self::deliver_source(store, client, source, cx)
                        .await
                        .map_err(|error| Arc::<str>::from(format!("{error:#}")))
                })
                .shared();
            pending.insert(
                path,
                SourceQueue {
                    latest: Some((submission, command)),
                    completion: completion.clone(),
                },
            );
            completion
        };
        cx.spawn(async move |_, _| completion.await.map_err(|message| anyhow!("{message}")))
    }

    async fn deliver_source(
        store: WeakEntity<Self>,
        client: Arc<DebugAdapterClient>,
        path: Arc<Path>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let session = client.id();
        loop {
            let (submission, command) = store
                .update(cx, |store, _| {
                    store
                        .adapters
                        .get_mut(&session)?
                        .pending
                        .get_mut(&path)?
                        .latest
                        .take()
                })?
                .context("breakpoint session closed")?;
            let expected = command.breakpoints.len();
            let client = client.clone();
            let request = cx.background_spawn(async move {
                let response = client
                    .request::<dap::requests::SetBreakpoints>(command.to_dap())
                    .await?;
                command.response_from_dap(response)
            });
            let result = futures::select_biased! {
                response = request.fuse() => response,
                _ = cx.background_executor().timer(Duration::from_secs(10)).fuse() =>
                    Err(anyhow!("timed out setting breakpoints")),
            };
            let (done, result) = store.update(cx, |store, cx| {
                let result =
                    result.and_then(|reply| store.accept_response(submission, expected, reply, cx));
                let Some(adapter) = store.adapters.get_mut(&session) else {
                    return (true, Err(anyhow!("breakpoint session closed")));
                };
                let done = adapter
                    .pending
                    .get(&path)
                    .is_none_or(|queue| queue.latest.is_none());
                if done {
                    adapter.pending.remove(&path);
                }
                (done, result)
            })?;
            if done {
                return result;
            }
            if let Err(error) = result {
                log::warn!("superseded breakpoint request failed: {error:#}");
            }
        }
    }

    fn accept_response(
        &mut self,
        submission: Submission,
        expected: usize,
        mut reply: Vec<dap::Breakpoint>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let has_target = expected != submission.entries.len();
        if reply.len() != expected {
            // Some adapters acknowledge the request without any per-line
            // information. Never attribute a partial list by position.
            if has_target {
                bail!("debug adapter did not acknowledge the Run to Cursor target");
            }
            return Ok(());
        }
        if has_target && let Some(target) = reply.pop() {
            // Run to Cursor has no project marker. Its ID must not leak
            // into a later changed or removed event for a different marker.
            if let Some(id) = target.id
                && let Some(adapter) = self.adapters.get_mut(&submission.session)
            {
                adapter.ids.insert(id, None);
            }
            if let Some(adapter) = self.adapters.get_mut(&submission.session) {
                adapter.run_to = target.line.and_then(|line| {
                    Some((
                        submission.path.clone(),
                        u32::try_from(line.checked_sub(1)?).ok()?,
                    ))
                });
            }
            if !target.verified {
                bail!("debug adapter could not verify the Run to Cursor target");
            }
            if target
                .source
                .as_ref()
                .is_some_and(|source| !matches_source(&submission.path, source))
            {
                bail!("debug adapter returned a different source for Run to Cursor");
            }
        }
        if !has_target
            && let Some(adapter) = self.adapters.get_mut(&submission.session)
            && adapter
                .run_to
                .as_ref()
                .is_some_and(|(path, _)| *path == submission.path)
        {
            adapter.run_to = None;
        }
        self.finish_submission(submission, reply, cx);
        Ok(())
    }

    pub(in crate::debugger) fn prepare_submission(
        &mut self,
        session: SessionId,
        path: Arc<Path>,
        muted: bool,
        cx: &App,
    ) -> (Submission, Vec<dap::SourceBreakpoint>) {
        let adapter = self.adapters.entry(session).or_default();
        if muted {
            // Muting uninstalls project markers in this session only.
            adapter.activation = Arc::new(());
        }
        let mut submission = Submission {
            path: path.clone(),
            session,
            request: Arc::new(()),
            document: None,
            entries: Vec::new(),
        };
        let mut outgoing = Vec::new();
        if let Some(file) = self.breakpoints.get_mut(&path) {
            file.submissions.insert(session, submission.request.clone());
            let snapshot = file.buffer.read(cx).text_snapshot();
            submission.document = Some(snapshot.version().clone());
            for (index, entry) in file.breakpoints.iter_mut().enumerate() {
                entry.session_state.remove(&session);
                let point = &entry.bp;
                if muted
                    || entry.pending_hit.is_some()
                    || point.bp.is_disabled()
                    || !snapshot.can_resolve(&point.position)
                {
                    continue;
                }
                let row = point.position.summary::<Point>(&snapshot).row;
                outgoing.push(dap::SourceBreakpoint::from(SourceBreakpoint {
                    path: path.clone(),
                    row,
                    state: point.bp.state,
                    condition: point.bp.condition.clone(),
                    hit_condition: point.bp.hit_condition.clone(),
                    message: point.bp.message.clone(),
                }));
                submission.entries.push((
                    index,
                    Binding {
                        path: path.clone(),
                        marker: Arc::downgrade(&entry.identity),
                        activation: Arc::downgrade(&adapter.activation),
                        row,
                    },
                ));
            }
        }
        (submission, outgoing)
    }

    pub(in crate::debugger) fn finish_submission(
        &mut self,
        submission: Submission,
        reply: Vec<dap::Breakpoint>,
        cx: &mut Context<Self>,
    ) {
        let Some(ids) = self
            .adapters
            .get_mut(&submission.session)
            .map(|adapter| &mut adapter.ids)
        else {
            return;
        };
        if submission.entries.len() != reply.len() {
            return;
        }
        let mut current = self.breakpoints.get_mut(&submission.path).filter(|file| {
            file.submissions
                .get(&submission.session)
                .is_some_and(|id| Arc::ptr_eq(id, &submission.request))
                && submission.document.as_ref()
                    == Some(file.buffer.read(cx).as_text_snapshot().version())
        });
        for ((index, binding), actual) in submission.entries.into_iter().zip(reply) {
            let same_source = actual
                .source
                .as_ref()
                .is_none_or(|source| matches_source(&submission.path, source));
            let marker = binding.marker.clone();
            if let Some(id) = actual.id {
                // Keep a tombstone even when an older response arrived last.
                // Its delayed events must never reach a replacement marker.
                let binding = same_source.then_some(binding);
                ids.entry(id)
                    .and_modify(|known| {
                        if !known
                            .as_ref()
                            .zip(binding.as_ref())
                            .is_some_and(|(known, received)| known.same_marker(received))
                        {
                            *known = None;
                        }
                    })
                    .or_insert(binding);
            }
            let Some(file) = current.as_mut() else {
                continue;
            };
            // A consumed marker can disappear between stop and resume.
            // It was already excluded from this replacement, so remaining
            // entries still belong to the request even if their indices moved.
            let matches =
                |entry: &super::StatefulBreakpoint| Arc::as_ptr(&entry.identity) == marker.as_ptr();
            let Some(index) = file
                .breakpoints
                .get(index)
                .filter(|entry| matches(entry))
                .map(|_| index)
                .or_else(|| file.breakpoints.iter().position(matches))
            else {
                continue;
            };
            let Some(entry) = file
                .breakpoints
                .get_mut(index)
                .filter(|entry| entry.pending_hit.is_none())
            else {
                continue;
            };
            let row = actual
                .line
                .and_then(|line| u32::try_from(line.checked_sub(1)?).ok());
            entry.session_state.insert(
                submission.session,
                BreakpointSessionState {
                    // A later changed event may contain only an ID. Never
                    // associate a foreign ID with this file in the first place.
                    id: if same_source { actual.id } else { None },
                    verified: actual.verified && same_source,
                    row: if same_source { row } else { None },
                },
            );
        }
        cx.notify();
    }

    pub(super) fn run_to_row(&self, session: SessionId, path: &Path) -> Option<u32> {
        let (source, row) = self.adapters.get(&session)?.run_to.as_ref()?;
        (source.as_ref() == path).then_some(*row)
    }

    pub(super) fn owns_adapter_id(&self, session: SessionId, id: u64, identity: &Arc<()>) -> bool {
        self.adapters
            .get(&session)
            .and_then(|adapter| adapter.ids.get(&id))
            .and_then(Option::as_ref)
            .is_some_and(|binding| {
                binding.activation.upgrade().is_some()
                    && binding
                        .marker
                        .upgrade()
                        .is_some_and(|marker| Arc::ptr_eq(&marker, identity))
            })
    }

    pub(in crate::debugger) fn update_session_breakpoint(
        &mut self,
        session: SessionId,
        reason: dap::BreakpointEventReason,
        breakpoint: dap::Breakpoint,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = breakpoint.id else { return };
        let Some(binding) = self
            .adapters
            .get(&session)
            .and_then(|adapter| adapter.ids.get(&id))
            .and_then(Option::as_ref)
        else {
            return;
        };
        if binding.activation.upgrade().is_none() {
            return;
        }
        if breakpoint
            .source
            .as_ref()
            .is_some_and(|source| !matches_source(&binding.path, source))
        {
            return;
        }
        let Some(marker) = binding.marker.upgrade() else {
            return;
        };
        let Some(state) = self
            .breakpoints
            .get_mut(&binding.path)
            .and_then(|file| {
                file.breakpoints
                    .iter_mut()
                    .find(|entry| Arc::ptr_eq(&entry.identity, &marker))
            })
            .and_then(|entry| entry.session_state.get_mut(&session))
            .filter(|state| state.id == Some(id))
        else {
            return;
        };
        if matches!(reason, dap::BreakpointEventReason::Removed) {
            state.id = None;
            state.verified = false;
            state.row = None;
        } else {
            state.verified = breakpoint.verified;
            if let Some(line) = breakpoint.line {
                state.row = line
                    .checked_sub(1)
                    .and_then(|line| u32::try_from(line).ok());
            }
        }
        cx.notify();
    }

    pub(in crate::debugger) fn forget_session(
        &mut self,
        session: SessionId,
        cx: &mut Context<Self>,
    ) {
        self.retire_temporary_hits(session, None, cx);
        self.adapters.remove(&session);
        for file in self.breakpoints.values_mut() {
            file.submissions.remove(&session);
            for entry in &mut file.breakpoints {
                entry.session_state.remove(&session);
            }
        }
        cx.notify();
    }
}
