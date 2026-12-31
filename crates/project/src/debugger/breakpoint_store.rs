//! Module for managing breakpoints in a project.
//!
//! Breakpoints are separate from a session because they're not associated with any particular debug session. They can also be set up without a session running.
use anyhow::{Context as _, Result};
pub use breakpoints_in_file::{BreakpointSessionState, BreakpointWithPosition};
use breakpoints_in_file::{BreakpointsInFile, StatefulBreakpoint};
use collections::{BTreeMap, HashMap};
use dap::{StackFrameId, client::SessionId};
use gpui::{
    App, AppContext, AsyncApp, Context, Entity, EntityId, EventEmitter, Subscription, Task,
};
use itertools::Itertools;
use language::{Buffer, BufferSnapshot, proto::serialize_anchor as serialize_text_anchor};
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self},
};
use settings::Settings as _;
use std::{hash::Hash, ops::Range, path::Path, sync::Arc};
use text::{Bias, Point, PointUtf16, Unclipped};
use util::ResultExt as _;

use crate::{ProjectPath, buffer_store::BufferStore, worktree_store::WorktreeStore};

use super::session::ThreadId;

mod delivery;
mod hits;

mod breakpoints_in_file {
    use collections::HashMap;
    use language::BufferEvent;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BreakpointWithPosition {
        pub position: text::Anchor,
        pub bp: Breakpoint,
    }

    /// A breakpoint with per-session data about it's state (as seen by the Debug Adapter).
    #[derive(Clone, Debug)]
    pub struct StatefulBreakpoint {
        pub(super) identity: Arc<()>,
        pub(super) pending_hit: Option<hits::PendingHit>,
        pub bp: BreakpointWithPosition,
        pub session_state: HashMap<SessionId, BreakpointSessionState>,
    }

    impl StatefulBreakpoint {
        pub(super) fn new(bp: BreakpointWithPosition) -> Self {
            Self {
                identity: Arc::new(()),
                pending_hit: None,
                bp,
                session_state: Default::default(),
            }
        }
        pub(super) fn edit_properties(&mut self) -> &mut Breakpoint {
            // Reinstalling on the same line can reuse the old adapter ID.
            // Keep unchanged siblings eligible for later verification events.
            self.identity = Arc::new(());
            self.pending_hit = None;
            &mut self.bp.bp
        }

        pub(super) fn position(&self) -> &text::Anchor {
            &self.bp.position
        }
    }

    #[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
    pub struct BreakpointSessionState {
        /// Session-specific identifier for the breakpoint, as assigned by Debug Adapter.
        pub id: Option<u64>,
        pub verified: bool,
        /// Actual zero-based line reported by the adapter, which may have
        /// relocated a breakpoint to another executable line.
        pub row: Option<u32>,
    }
    #[derive(Clone)]
    pub(super) struct BreakpointsInFile {
        pub(super) buffer: Entity<Buffer>,
        // TODO: This is.. less than ideal, as it's O(n) and does not return entries in order. We'll have to change TreeMap to support passing in the context for comparisons
        pub(super) breakpoints: Vec<StatefulBreakpoint>,
        pub(super) submissions: HashMap<SessionId, Arc<()>>,
        _subscription: Arc<Subscription>,
    }

    impl BreakpointsInFile {
        pub(super) fn invalidate(&mut self) {
            self.submissions.clear();
            for entry in &mut self.breakpoints {
                entry.session_state.clear();
            }
        }

        pub(super) fn new(buffer: Entity<Buffer>, cx: &mut Context<BreakpointStore>) -> Self {
            let subscription = Arc::from(cx.subscribe(
                &buffer,
                |breakpoint_store, buffer, event, cx| match event {
                    BufferEvent::Edited { .. } => {
                        if let Some(path) = BreakpointStore::abs_path_from_buffer(&buffer, cx)
                            && let Some(file) = breakpoint_store.breakpoints.get_mut(&path)
                            && file.buffer == buffer
                        {
                            file.invalidate();
                            cx.notify();
                        }
                    }
                    BufferEvent::Saved => {
                        if let Some(abs_path) = BreakpointStore::abs_path_from_buffer(&buffer, cx) {
                            cx.emit(BreakpointStoreEvent::BreakpointsUpdated(
                                abs_path,
                                BreakpointUpdatedReason::FileSaved,
                            ));
                        }
                    }
                    BufferEvent::FileHandleChanged => {
                        breakpoint_store.file_handle_changed(&buffer, cx);
                    }
                    _ => {}
                },
            ));

            BreakpointsInFile {
                buffer,
                breakpoints: Vec::new(),
                submissions: HashMap::default(),
                _subscription: subscription,
            }
        }
    }
}

#[derive(Clone)]
struct RemoteBreakpointStore {
    upstream_client: AnyProtoClient,
    upstream_project_id: u64,
}

#[derive(Clone)]
enum BreakpointStoreMode {
    Local,
    Remote(RemoteBreakpointStore),
}

#[derive(Clone, PartialEq)]
pub struct ActiveStackFrame {
    pub session_id: SessionId,
    pub thread_id: ThreadId,
    pub stack_frame_id: StackFrameId,
    pub path: Arc<Path>,
    pub position: text::Anchor,
}

pub struct BreakpointStore {
    buffer_store: Entity<BufferStore>,
    worktree_store: Entity<WorktreeStore>,
    breakpoints: BTreeMap<Arc<Path>, BreakpointsInFile>,
    adapters: HashMap<SessionId, delivery::AdapterState>,
    downstream_client: Option<(AnyProtoClient, u64)>,
    active_stack_frame: Option<ActiveStackFrame>,
    active_debug_line_pane_id: Option<EntityId>,
    // E.g ssh
    mode: BreakpointStoreMode,
}

impl BreakpointStore {
    pub fn init(client: &AnyProtoClient) {
        client.add_entity_request_handler(Self::handle_toggle_breakpoint);
        client.add_entity_message_handler(Self::handle_breakpoints_for_file);
    }
    pub fn local(worktree_store: Entity<WorktreeStore>, buffer_store: Entity<BufferStore>) -> Self {
        BreakpointStore {
            breakpoints: BTreeMap::new(),
            adapters: HashMap::default(),
            mode: BreakpointStoreMode::Local,
            buffer_store,
            worktree_store,
            downstream_client: None,
            active_stack_frame: Default::default(),
            active_debug_line_pane_id: None,
        }
    }

    pub(crate) fn remote(
        upstream_project_id: u64,
        upstream_client: AnyProtoClient,
        buffer_store: Entity<BufferStore>,
        worktree_store: Entity<WorktreeStore>,
    ) -> Self {
        BreakpointStore {
            breakpoints: BTreeMap::new(),
            adapters: HashMap::default(),
            mode: BreakpointStoreMode::Remote(RemoteBreakpointStore {
                upstream_client,
                upstream_project_id,
            }),
            buffer_store,
            worktree_store,
            downstream_client: None,
            active_stack_frame: Default::default(),
            active_debug_line_pane_id: None,
        }
    }

    pub fn shared(&mut self, project_id: u64, downstream_client: AnyProtoClient) {
        self.downstream_client = Some((downstream_client, project_id));
    }

    pub(crate) fn unshared(&mut self, cx: &mut Context<Self>) {
        self.downstream_client.take();

        cx.notify();
    }

    async fn handle_breakpoints_for_file(
        this: Entity<Self>,
        message: TypedEnvelope<proto::BreakpointsForFile>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        if message.payload.breakpoints.is_empty() {
            return Ok(());
        }

        let buffer = this
            .update(&mut cx, |this, cx| {
                let path = this
                    .worktree_store
                    .read(cx)
                    .project_path_for_absolute_path(message.payload.path.as_ref(), cx)?;
                Some(
                    this.buffer_store
                        .update(cx, |this, cx| this.open_buffer(path, cx)),
                )
            })
            .context("Invalid project path")?
            .await?;

        this.update(&mut cx, move |this, cx| {
            let bps = this
                .breakpoints
                .entry(Arc::<Path>::from(message.payload.path.as_ref()))
                .or_insert_with(|| BreakpointsInFile::new(buffer, cx));

            bps.breakpoints = message
                .payload
                .breakpoints
                .into_iter()
                .filter_map(|breakpoint| {
                    let position = language::proto::deserialize_anchor(breakpoint.position?)?;
                    let session_state = breakpoint
                        .session_state
                        .iter()
                        .map(|(session_id, state)| {
                            let state = BreakpointSessionState {
                                id: Some(state.id),
                                verified: state.verified,
                                row: None,
                            };
                            (SessionId::from_proto(*session_id), state)
                        })
                        .collect();
                    let breakpoint = Breakpoint::from_proto(breakpoint)?;
                    let bp = BreakpointWithPosition {
                        position,
                        bp: breakpoint,
                    };

                    Some(StatefulBreakpoint {
                        session_state,
                        ..StatefulBreakpoint::new(bp)
                    })
                })
                .collect();

            cx.notify();
        });

        Ok(())
    }

    async fn handle_toggle_breakpoint(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ToggleBreakpoint>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let path = this
            .update(&mut cx, |this, cx| {
                this.worktree_store
                    .read(cx)
                    .project_path_for_absolute_path(message.payload.path.as_ref(), cx)
            })
            .context("Could not resolve provided abs path")?;
        let buffer = this
            .update(&mut cx, |this, cx| {
                this.buffer_store.read(cx).get_by_path(&path)
            })
            .context("Could not find buffer for a given path")?;
        let breakpoint = message
            .payload
            .breakpoint
            .context("Breakpoint not present in RPC payload")?;
        let position = language::proto::deserialize_anchor(
            breakpoint
                .position
                .context("Anchor not present in RPC payload")?,
        )
        .context("Anchor deserialization failed")?;
        let breakpoint =
            Breakpoint::from_proto(breakpoint).context("Could not deserialize breakpoint")?;

        this.update(&mut cx, |this, cx| {
            this.toggle_breakpoint(
                buffer,
                BreakpointWithPosition {
                    position,
                    bp: breakpoint,
                },
                BreakpointEditAction::Toggle,
                cx,
            );
        });
        Ok(proto::Ack {})
    }

    pub(crate) fn broadcast(&self) {
        if let Some((client, project_id)) = &self.downstream_client {
            for (path, breakpoint_set) in &self.breakpoints {
                if breakpoint_set
                    .breakpoints
                    .iter()
                    .all(|entry| entry.bp.bp.state.is_temporary())
                {
                    continue;
                }
                client
                    .send(proto::BreakpointsForFile {
                        project_id: *project_id,
                        path: path.to_string_lossy().into_owned(),
                        breakpoints: breakpoint_set
                            .breakpoints
                            .iter()
                            .filter_map(|breakpoint| {
                                breakpoint.bp.bp.to_proto(
                                    path,
                                    breakpoint.position(),
                                    &breakpoint.session_state,
                                )
                            })
                            .collect(),
                    })
                    .log_err();
            }
        }
    }

    pub fn abs_path_from_buffer(buffer: &Entity<Buffer>, cx: &App) -> Option<Arc<Path>> {
        worktree::File::from_dyn(buffer.read(cx).file())
            .map(|file| file.worktree.read(cx).absolutize(&file.path))
            .map(Arc::<Path>::from)
    }

    fn file_handle_changed(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let new_path = Self::abs_path_from_buffer(buffer, cx).filter(|_| {
            buffer
                .read(cx)
                .file()
                .is_some_and(|file| !file.disk_state().is_deleted())
        });
        if new_path.as_ref().is_some_and(|path| {
            self.breakpoints
                .get(path)
                .is_some_and(|file| file.buffer == *buffer)
        }) {
            return;
        }
        let Some(old_path) = self
            .breakpoints
            .iter()
            .find(|(_, file)| file.buffer == *buffer)
            .map(|(path, _)| path.clone())
        else {
            return;
        };
        let Some(mut file) = self.breakpoints.remove(&old_path) else {
            return;
        };
        // DAP replaces all breakpoints for one source. A rename therefore
        // needs an empty replacement for the old path as well as the new set.
        cx.emit(BreakpointStoreEvent::BreakpointsUpdated(
            old_path,
            BreakpointUpdatedReason::Toggled,
        ));
        if let Some(path) = new_path
            && !self.breakpoints.contains_key(&path)
        {
            file.invalidate();
            self.breakpoints.insert(path.clone(), file);
            cx.emit(BreakpointStoreEvent::BreakpointsUpdated(
                path,
                BreakpointUpdatedReason::Toggled,
            ));
        }
        cx.notify();
    }

    pub fn supports_temporary_breakpoints(&self) -> bool {
        matches!(self.mode, BreakpointStoreMode::Local) && self.downstream_client.is_none()
    }

    pub fn can_set_temporary_breakpoint(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.supports_temporary_breakpoints()
            && worktree::File::from_dyn(buffer.read(cx).file())
                .is_some_and(|file| file.is_local && !file.is_private)
    }

    pub fn toggle_breakpoint(
        &mut self,
        buffer: Entity<Buffer>,
        mut breakpoint: BreakpointWithPosition,
        edit_action: BreakpointEditAction,
        cx: &mut Context<Self>,
    ) {
        let Some(abs_path) = Self::abs_path_from_buffer(&buffer, cx) else {
            return;
        };

        let temporary_toggle = matches!(edit_action, BreakpointEditAction::ToggleTemporary);
        let expects_temporary = breakpoint.bp.state.is_temporary();
        let existing_temporary = self.breakpoints.get(&abs_path).and_then(|file| {
            file.breakpoints.iter().find(|entry| {
                entry.bp.position == breakpoint.position && entry.bp.bp.state.is_temporary()
            })
        });
        if (temporary_toggle || expects_temporary || existing_temporary.is_some())
            && (!self.can_set_temporary_breakpoint(&buffer, cx)
                || !buffer
                    .read(cx)
                    .as_text_snapshot()
                    .can_resolve(&breakpoint.position))
        {
            return;
        }
        // A condition editor can outlive the marker it was opened for.
        if expects_temporary
            && !temporary_toggle
            && existing_temporary.is_none_or(|entry| entry.bp != breakpoint)
        {
            return;
        }
        if existing_temporary.is_some()
            && (matches!(edit_action, BreakpointEditAction::EditLogMessage(_))
                || (!expects_temporary
                    && matches!(
                        edit_action,
                        BreakpointEditAction::InvertState | BreakpointEditAction::Toggle
                    )))
        {
            return;
        }

        let breakpoint_set = self
            .breakpoints
            .entry(abs_path.clone())
            .or_insert_with(|| BreakpointsInFile::new(buffer.clone(), cx));

        // Buffers changed for the file, migrate breakpoints to the new buffer
        if breakpoint_set.buffer != buffer {
            let old_snapshot = breakpoint_set.buffer.read(cx).snapshot();
            let new_snapshot = buffer.read(cx).snapshot();
            let breakpoints = breakpoint_set
                .breakpoints
                .drain(..)
                .map(|mut breakpoint| {
                    let old_position =
                        old_snapshot.summary_for_anchor::<PointUtf16>(breakpoint.position());
                    let new_position = PointUtf16::new(old_position.row, 0);
                    let new_position =
                        new_snapshot.clip_point_utf16(Unclipped(new_position), Bias::Left);
                    breakpoint.identity = Arc::new(());
                    breakpoint.bp.position = new_snapshot.anchor_after(new_position);
                    breakpoint
                })
                .collect();
            *breakpoint_set = BreakpointsInFile::new(buffer, cx);
            breakpoint_set.breakpoints = breakpoints;
        }

        match edit_action {
            BreakpointEditAction::ToggleTemporary => {
                let snapshot = breakpoint_set.buffer.read(cx).text_snapshot();
                let row = breakpoint.position.summary::<Point>(&snapshot).row;
                let mut matches =
                    breakpoint_set
                        .breakpoints
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| {
                            snapshot.can_resolve(item.position())
                                && item.position().summary::<Point>(&snapshot).row == row
                        });
                if let Some((index, existing)) = matches.next() {
                    // A temporary action must never remove a permanent breakpoint
                    // or guess between anchors that collapsed onto one line.
                    if matches.next().is_some() || !existing.bp.bp.state.is_temporary() {
                        return;
                    }
                    breakpoint_set.breakpoints.remove(index);
                } else {
                    breakpoint.bp = Breakpoint::new_standard();
                    breakpoint.bp.state = BreakpointState::Temporary { enabled: true };
                    breakpoint_set
                        .breakpoints
                        .push(StatefulBreakpoint::new(breakpoint.clone()));
                }
            }
            BreakpointEditAction::Toggle => {
                let len_before = breakpoint_set.breakpoints.len();
                breakpoint_set
                    .breakpoints
                    .retain(|value| breakpoint != value.bp);
                if len_before == breakpoint_set.breakpoints.len() {
                    // We did not remove any breakpoint, hence let's toggle one.
                    breakpoint_set
                        .breakpoints
                        .push(StatefulBreakpoint::new(breakpoint.clone()));
                }
            }
            BreakpointEditAction::InvertState => {
                if let Some(bp) = breakpoint_set
                    .breakpoints
                    .iter_mut()
                    .find(|value| breakpoint == value.bp)
                {
                    let bp = bp.edit_properties();
                    bp.state = bp.state.inverted();
                } else {
                    breakpoint.bp.state = BreakpointState::Disabled;
                    breakpoint_set
                        .breakpoints
                        .push(StatefulBreakpoint::new(breakpoint.clone()));
                }
            }
            BreakpointEditAction::EditLogMessage(log_message) => {
                if !log_message.is_empty() {
                    let found_bp = breakpoint_set.breakpoints.iter_mut().find_map(|bp| {
                        if breakpoint.position == *bp.position() {
                            Some(bp.edit_properties())
                        } else {
                            None
                        }
                    });

                    if let Some(found_bp) = found_bp {
                        found_bp.message = Some(log_message);
                    } else {
                        breakpoint.bp.message = Some(log_message);
                        // We did not remove any breakpoint, hence let's toggle one.
                        breakpoint_set
                            .breakpoints
                            .push(StatefulBreakpoint::new(breakpoint.clone()));
                    }
                } else if breakpoint.bp.message.is_some() {
                    if let Some(position) = breakpoint_set
                        .breakpoints
                        .iter()
                        .find_position(|other| breakpoint == other.bp)
                        .map(|res| res.0)
                    {
                        breakpoint_set.breakpoints.remove(position);
                    } else {
                        log::error!("Failed to find position of breakpoint to delete")
                    }
                }
            }
            BreakpointEditAction::EditHitCondition(hit_condition) => {
                if !hit_condition.is_empty() {
                    let found_bp = breakpoint_set.breakpoints.iter_mut().find_map(|other| {
                        if breakpoint.position == *other.position() {
                            Some(other.edit_properties())
                        } else {
                            None
                        }
                    });

                    if let Some(found_bp) = found_bp {
                        found_bp.hit_condition = Some(hit_condition);
                    } else {
                        breakpoint.bp.hit_condition = Some(hit_condition);
                        // We did not remove any breakpoint, hence let's toggle one.
                        breakpoint_set
                            .breakpoints
                            .push(StatefulBreakpoint::new(breakpoint.clone()))
                    }
                } else if breakpoint.bp.hit_condition.is_some() {
                    if let Some(position) = breakpoint_set
                        .breakpoints
                        .iter()
                        .find_position(|bp| breakpoint == bp.bp)
                        .map(|res| res.0)
                    {
                        if expects_temporary {
                            if let Some(entry) = breakpoint_set.breakpoints.get_mut(position) {
                                entry.edit_properties().hit_condition = None;
                            }
                        } else {
                            breakpoint_set.breakpoints.remove(position);
                        }
                    } else {
                        log::error!("Failed to find position of breakpoint to delete")
                    }
                }
            }
            BreakpointEditAction::EditCondition(condition) => {
                if !condition.is_empty() {
                    let found_bp = breakpoint_set.breakpoints.iter_mut().find_map(|other| {
                        if breakpoint.position == *other.position() {
                            Some(other.edit_properties())
                        } else {
                            None
                        }
                    });

                    if let Some(found_bp) = found_bp {
                        found_bp.condition = Some(condition);
                    } else {
                        breakpoint.bp.condition = Some(condition);
                        // We did not remove any breakpoint, hence let's toggle one.
                        breakpoint_set
                            .breakpoints
                            .push(StatefulBreakpoint::new(breakpoint.clone()));
                    }
                } else if breakpoint.bp.condition.is_some() {
                    if let Some(position) = breakpoint_set
                        .breakpoints
                        .iter()
                        .find_position(|bp| breakpoint == bp.bp)
                        .map(|res| res.0)
                    {
                        if expects_temporary {
                            if let Some(entry) = breakpoint_set.breakpoints.get_mut(position) {
                                entry.edit_properties().condition = None;
                            }
                        } else {
                            breakpoint_set.breakpoints.remove(position);
                        }
                    } else {
                        log::error!("Failed to find position of breakpoint to delete")
                    }
                }
            }
        }

        breakpoint_set.invalidate();
        if breakpoint_set.breakpoints.is_empty() {
            self.breakpoints.remove(&abs_path);
        }
        if let BreakpointStoreMode::Remote(remote) = &self.mode {
            if let Some(breakpoint) =
                breakpoint
                    .bp
                    .to_proto(&abs_path, &breakpoint.position, &HashMap::default())
            {
                cx.background_spawn(remote.upstream_client.request(proto::ToggleBreakpoint {
                    project_id: remote.upstream_project_id,
                    path: abs_path.to_string_lossy().into_owned(),
                    breakpoint: Some(breakpoint),
                }))
                .detach();
            }
        } else if let Some((client, project_id)) = &self.downstream_client {
            let breakpoints = self
                .breakpoints
                .get(&abs_path)
                .map(|breakpoint_set| {
                    breakpoint_set
                        .breakpoints
                        .iter()
                        .filter_map(|bp| {
                            bp.bp
                                .bp
                                .to_proto(&abs_path, bp.position(), &bp.session_state)
                        })
                        .collect()
                })
                .unwrap_or_default();

            client
                .send(proto::BreakpointsForFile {
                    project_id: *project_id,
                    path: abs_path.to_string_lossy().into_owned(),
                    breakpoints,
                })
                .log_err();
        }

        cx.emit(BreakpointStoreEvent::BreakpointsUpdated(
            abs_path,
            BreakpointUpdatedReason::Toggled,
        ));
        cx.notify();
    }

    pub fn clear_breakpoints(&mut self, cx: &mut Context<Self>) {
        let breakpoint_paths = self.breakpoints.keys().cloned().collect();
        self.breakpoints.clear();
        cx.emit(BreakpointStoreEvent::BreakpointsCleared(breakpoint_paths));
    }

    pub fn breakpoints<'a>(
        &'a self,
        buffer: &'a Entity<Buffer>,
        range: Option<Range<text::Anchor>>,
        buffer_snapshot: &'a BufferSnapshot,
        cx: &App,
    ) -> impl Iterator<Item = (&'a BreakpointWithPosition, Option<BreakpointSessionState>)> + 'a
    {
        let abs_path = Self::abs_path_from_buffer(buffer, cx);
        let active_session_id = self
            .active_stack_frame
            .as_ref()
            .map(|frame| frame.session_id);
        abs_path
            .and_then(|path| self.breakpoints.get(&path))
            .into_iter()
            .flat_map(move |file_breakpoints| {
                file_breakpoints.breakpoints.iter().filter_map({
                    let range = range.clone();
                    move |bp| {
                        if !buffer_snapshot.can_resolve(bp.position()) {
                            return None;
                        }

                        if let Some(range) = &range
                            && (bp.position().cmp(&range.start, buffer_snapshot).is_lt()
                                || bp.position().cmp(&range.end, buffer_snapshot).is_gt())
                        {
                            return None;
                        }
                        let session_state = active_session_id
                            .and_then(|id| bp.session_state.get(&id))
                            .copied();
                        Some((&bp.bp, session_state))
                    }
                })
            })
    }

    pub fn active_position(&self) -> Option<&ActiveStackFrame> {
        self.active_stack_frame.as_ref()
    }

    pub fn active_debug_line_pane_id(&self) -> Option<EntityId> {
        self.active_debug_line_pane_id
    }

    pub fn set_active_debug_pane_id(&mut self, pane_id: EntityId) {
        self.active_debug_line_pane_id = Some(pane_id);
    }

    pub fn remove_active_position(
        &mut self,
        session_id: Option<SessionId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(session_id) = session_id
            && !self
                .active_stack_frame
                .as_ref()
                .is_some_and(|frame| frame.session_id == session_id)
        {
            return;
        }

        self.active_stack_frame.take();
        self.active_debug_line_pane_id = None;
        cx.emit(BreakpointStoreEvent::ClearDebugLines);
        cx.notify();
    }

    pub fn set_active_position(&mut self, position: ActiveStackFrame, cx: &mut Context<Self>) {
        if self
            .active_stack_frame
            .as_ref()
            .is_some_and(|active_position| active_position == &position)
        {
            cx.emit(BreakpointStoreEvent::SetDebugLine);
            return;
        }

        if self.active_stack_frame.is_some() {
            cx.emit(BreakpointStoreEvent::ClearDebugLines);
        }

        self.active_stack_frame = Some(position);

        cx.emit(BreakpointStoreEvent::SetDebugLine);
        cx.notify();
    }

    pub fn breakpoint_at_row(
        &self,
        path: &Path,
        row: u32,
        cx: &App,
    ) -> Option<(Entity<Buffer>, BreakpointWithPosition)> {
        self.breakpoints.get(path).and_then(|breakpoints| {
            let snapshot = breakpoints.buffer.read(cx).text_snapshot();

            breakpoints
                .breakpoints
                .iter()
                .find(|bp| bp.position().summary::<Point>(&snapshot).row == row)
                .map(|breakpoint| (breakpoints.buffer.clone(), breakpoint.bp.clone()))
        })
    }

    pub fn breakpoints_from_path(&self, path: &Arc<Path>) -> Vec<BreakpointWithPosition> {
        self.breakpoints
            .get(path)
            .map(|bp| bp.breakpoints.iter().map(|bp| bp.bp.clone()).collect())
            .unwrap_or_default()
    }

    pub fn source_breakpoints_from_path(
        &self,
        path: &Arc<Path>,
        cx: &App,
    ) -> Vec<SourceBreakpoint> {
        self.breakpoints
            .get(path)
            .map(|bp| {
                let snapshot = bp.buffer.read(cx).snapshot();
                bp.breakpoints
                    .iter()
                    .map(|bp| {
                        let position = snapshot.summary_for_anchor::<PointUtf16>(bp.position()).row;
                        let bp = &bp.bp;
                        SourceBreakpoint {
                            row: position,
                            path: path.clone(),
                            state: bp.bp.state,
                            message: bp.bp.message.clone(),
                            condition: bp.bp.condition.clone(),
                            hit_condition: bp.bp.hit_condition.clone(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.breakpoints.is_empty()
    }

    pub fn all_breakpoints(&self) -> BTreeMap<Arc<Path>, Vec<BreakpointWithPosition>> {
        self.breakpoints
            .iter()
            .map(|(path, bp)| {
                (
                    path.clone(),
                    bp.breakpoints.iter().map(|bp| bp.bp.clone()).collect(),
                )
            })
            .collect()
    }

    pub fn persistence_enabled(cx: &App) -> bool {
        dap::debugger_settings::DebuggerSettings::try_get(cx)
            .is_none_or(|settings| settings.save_breakpoints)
    }

    pub fn persistent_source_breakpoints(
        &self,
        cx: &App,
    ) -> BTreeMap<Arc<Path>, Vec<SourceBreakpoint>> {
        if !Self::persistence_enabled(cx) {
            return BTreeMap::new();
        }
        self.collect_source_breakpoints(false, cx)
    }

    pub fn all_source_breakpoints(&self, cx: &App) -> BTreeMap<Arc<Path>, Vec<SourceBreakpoint>> {
        self.collect_source_breakpoints(true, cx)
    }

    fn collect_source_breakpoints(
        &self,
        include_consumed: bool,
        cx: &App,
    ) -> BTreeMap<Arc<Path>, Vec<SourceBreakpoint>> {
        self.breakpoints
            .iter()
            .map(|(path, bp)| {
                let snapshot = bp.buffer.read(cx).snapshot();
                (
                    path.clone(),
                    bp.breakpoints
                        .iter()
                        .filter(|breakpoint| include_consumed || breakpoint.pending_hit.is_none())
                        .map(|breakpoint| {
                            let position = snapshot
                                .summary_for_anchor::<PointUtf16>(breakpoint.position())
                                .row;
                            let breakpoint = &breakpoint.bp;
                            SourceBreakpoint {
                                row: position,
                                path: path.clone(),
                                message: breakpoint.bp.message.clone(),
                                state: breakpoint.bp.state,
                                hit_condition: breakpoint.bp.hit_condition.clone(),
                                condition: breakpoint.bp.condition.clone(),
                            }
                        })
                        .collect(),
                )
            })
            .filter(|(_, points): &(_, Vec<SourceBreakpoint>)| !points.is_empty())
            .collect()
    }

    pub fn with_serialized_breakpoints(
        &self,
        breakpoints: BTreeMap<Arc<Path>, Vec<SourceBreakpoint>>,
        cx: &mut Context<BreakpointStore>,
    ) -> Task<Result<()>> {
        if let BreakpointStoreMode::Local = &self.mode
            && Self::persistence_enabled(cx)
        {
            let worktree_store = self.worktree_store.downgrade();
            let buffer_store = self.buffer_store.downgrade();
            cx.spawn(async move |this, cx| {
                let mut new_breakpoints = BTreeMap::default();
                for (path, bps) in breakpoints {
                    if bps.is_empty() {
                        continue;
                    }
                    let (worktree, relative_path) = worktree_store
                        .update(cx, |this, cx| {
                            this.find_or_create_worktree(&path, false, cx)
                        })?
                        .await?;
                    let buffer = buffer_store
                        .update(cx, |this, cx| {
                            let path = ProjectPath {
                                worktree_id: worktree.read(cx).id(),
                                path: relative_path,
                            };
                            this.open_buffer(path, cx)
                        })?
                        .await;
                    let Ok(buffer) = buffer else {
                        log::error!("Todo: Serialized breakpoints which do not have buffer (yet)");
                        continue;
                    };
                    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());

                    let mut breakpoints_for_file =
                        this.update(cx, |_, cx| BreakpointsInFile::new(buffer, cx))?;

                    for bp in bps {
                        let max_point = snapshot.max_point_utf16();
                        let point = PointUtf16::new(bp.row, 0);
                        if point > max_point {
                            log::error!("skipping a deserialized breakpoint that's out of range");
                            continue;
                        }
                        let position = snapshot.anchor_after(point);
                        breakpoints_for_file
                            .breakpoints
                            .push(StatefulBreakpoint::new(BreakpointWithPosition {
                                position,
                                bp: Breakpoint {
                                    message: bp.message,
                                    state: bp.state,
                                    condition: bp.condition,
                                    hit_condition: bp.hit_condition,
                                },
                            }))
                    }
                    new_breakpoints.insert(path, breakpoints_for_file);
                }
                this.update(cx, |this, cx| {
                    if !Self::persistence_enabled(cx) {
                        return;
                    }
                    // File privacy and sharing may change while buffers open.
                    // Recheck the actual handle at publication, not the saved path.
                    new_breakpoints.retain(|path, file| {
                        let eligible = this.can_set_temporary_breakpoint(&file.buffer, cx)
                            && Self::abs_path_from_buffer(&file.buffer, cx).as_ref() == Some(path);
                        file.breakpoints.retain(|entry| {
                            !entry.bp.bp.state.is_temporary()
                                || (eligible && entry.bp.bp.message.is_none())
                        });
                        !file.breakpoints.is_empty()
                    });
                    for (path, count) in new_breakpoints.iter().map(|(path, bp_in_file)| {
                        (path.to_string_lossy(), bp_in_file.breakpoints.len())
                    }) {
                        let breakpoint_str = if count > 1 {
                            "breakpoints"
                        } else {
                            "breakpoint"
                        };
                        log::debug!("Deserialized {count} {breakpoint_str} at path: {path}");
                    }

                    this.breakpoints = new_breakpoints;

                    cx.notify();
                })?;

                Ok(())
            })
        } else {
            Task::ready(Ok(()))
        }
    }

    pub(crate) fn breakpoint_paths(&self) -> Vec<Arc<Path>> {
        self.breakpoints.keys().cloned().collect()
    }
}

#[derive(Clone, Copy)]
pub enum BreakpointUpdatedReason {
    TemporaryHit(SessionId),
    Toggled,
    FileSaved,
}

pub enum BreakpointStoreEvent {
    SetDebugLine,
    ClearDebugLines,
    BreakpointsUpdated(Arc<Path>, BreakpointUpdatedReason),
    BreakpointsCleared(Vec<Arc<Path>>),
}

impl EventEmitter<BreakpointStoreEvent> for BreakpointStore {}

type BreakpointMessage = Arc<str>;

#[derive(Clone, Debug)]
pub enum BreakpointEditAction {
    Toggle,
    ToggleTemporary,
    InvertState,
    EditLogMessage(BreakpointMessage),
    EditCondition(BreakpointMessage),
    EditHitCondition(BreakpointMessage),
}

#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
pub enum BreakpointState {
    Enabled,
    Disabled,
    Temporary { enabled: bool },
}

impl BreakpointState {
    pub fn is_temporary(self) -> bool {
        matches!(self, Self::Temporary { .. })
    }
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled | Self::Temporary { enabled: true })
    }
    pub fn is_disabled(self) -> bool {
        !self.is_enabled()
    }
    fn inverted(self) -> Self {
        match self {
            Self::Enabled => Self::Disabled,
            Self::Disabled => Self::Enabled,
            Self::Temporary { enabled } => Self::Temporary { enabled: !enabled },
        }
    }
    pub fn to_int(self) -> i32 {
        i32::from(self.is_disabled())
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Breakpoint {
    pub message: Option<BreakpointMessage>,
    /// How many times do we hit the breakpoint until we actually stop at it e.g. (2 = 2 times of the breakpoint action)
    pub hit_condition: Option<Arc<str>>,
    pub condition: Option<BreakpointMessage>,
    pub state: BreakpointState,
}

impl Breakpoint {
    pub fn new_standard() -> Self {
        Self {
            state: BreakpointState::Enabled,
            hit_condition: None,
            condition: None,
            message: None,
        }
    }

    pub fn new_log(log_message: &str) -> Self {
        Self {
            state: BreakpointState::Enabled,
            hit_condition: None,
            condition: None,
            message: Some(log_message.into()),
        }
    }

    fn to_proto(
        &self,
        _path: &Path,
        position: &text::Anchor,
        session_states: &HashMap<SessionId, BreakpointSessionState>,
    ) -> Option<client::proto::Breakpoint> {
        if self.state.is_temporary() {
            return None;
        }
        Some(client::proto::Breakpoint {
            position: Some(serialize_text_anchor(position)),
            state: if self.is_enabled() {
                proto::BreakpointState::Enabled.into()
            } else {
                proto::BreakpointState::Disabled.into()
            },
            message: self.message.as_ref().map(|s| String::from(s.as_ref())),
            condition: self.condition.as_ref().map(|s| String::from(s.as_ref())),
            hit_condition: self
                .hit_condition
                .as_ref()
                .map(|s| String::from(s.as_ref())),
            session_state: session_states
                .iter()
                .filter_map(|(session_id, state)| {
                    Some((
                        session_id.to_proto(),
                        proto::BreakpointSessionState {
                            id: state.id?,
                            verified: state.verified,
                        },
                    ))
                })
                .collect(),
        })
    }

    fn from_proto(breakpoint: client::proto::Breakpoint) -> Option<Self> {
        Some(Self {
            state: match proto::BreakpointState::try_from(breakpoint.state).ok() {
                Some(proto::BreakpointState::Disabled) => BreakpointState::Disabled,
                None | Some(proto::BreakpointState::Enabled) => BreakpointState::Enabled,
            },
            message: breakpoint.message.map(Into::into),
            condition: breakpoint.condition.map(Into::into),
            hit_condition: breakpoint.hit_condition.map(Into::into),
        })
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.state.is_enabled()
    }

    #[inline]
    pub fn is_disabled(&self) -> bool {
        self.state.is_disabled()
    }
}

/// Breakpoint for location within source code.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct SourceBreakpoint {
    pub row: u32,
    pub path: Arc<Path>,
    pub message: Option<Arc<str>>,
    pub condition: Option<Arc<str>>,
    pub hit_condition: Option<Arc<str>>,
    pub state: BreakpointState,
}

impl From<SourceBreakpoint> for dap::SourceBreakpoint {
    fn from(bp: SourceBreakpoint) -> Self {
        Self {
            line: bp.row as u64 + 1,
            column: None,
            condition: bp
                .condition
                .map(|condition| String::from(condition.as_ref())),
            hit_condition: bp
                .hit_condition
                .map(|hit_condition| String::from(hit_condition.as_ref())),
            log_message: bp.message.map(|message| String::from(message.as_ref())),
            mode: None,
        }
    }
}

#[cfg(test)]
mod tests;
