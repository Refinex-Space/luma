mod call_results;
mod type_hierarchy;
#[cfg(feature = "test-support")]
pub use type_hierarchy::JavaHierarchyPreview;

use call_results::{CallBatch, same_item};
use project::{
    navigation::{NavigationQuery, NavigationResults, NavigationScope},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};

use std::{
    collections::HashSet,
    ops::Range,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use editor::{
    Editor, EditorEvent, RowHighlightOptions,
    scroll::{Autoscroll, ScrollOffset},
    semantic_results,
};
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    Action, AnyView, App, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, HighlightStyle, ParentElement, Point, Render, Styled, StyledText,
    Subscription, Task, TextRun, WeakEntity, Window,
};
use language::{
    Buffer, BufferEvent, CodeLabel, File as _, Language, LanguageServerId, Location, Rope,
    ToOffset, ToPoint, ToPointUtf16, lsp_to_symbol_kind,
};
use picker::{Picker, PickerDelegate};
use project::{CallHierarchyItem, LspStoreEvent, Project, lsp_command::CallHierarchyResponse};
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{
    ListItem, ListItemSpacing, Tooltip, prelude::*, tooltip_container, utils::buffer_text_style,
};
use util::{ResultExt, paths::PathExt};
use workspace::{DismissDecision, ModalView, Workspace};
pub use zed_actions::{ShowIncomingCalls, ShowOutgoingCalls, ToggleDirection};

gpui::actions!(
    call_hierarchy,
    [
        /// Toggles between grouped callers or callees and individual call sites.
        ToggleCallSites,
        /// Cycles through the project, source worktree and source file.
        CycleCallScope,
        /// Pins the currently filtered call sites in the Find window.
        PinCallSites,
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CallHierarchyMode {
    #[default]
    Incoming,
    Outgoing,
}

impl CallHierarchyMode {
    fn title(self) -> &'static str {
        match self {
            Self::Incoming => ui::t("Incoming Calls"),
            Self::Outgoing => ui::t("Outgoing Calls"),
        }
    }

    fn opposite(self) -> Self {
        match self {
            CallHierarchyMode::Incoming => CallHierarchyMode::Outgoing,
            CallHierarchyMode::Outgoing => CallHierarchyMode::Incoming,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Call {
    pub item: CallHierarchyItem,
    pub target: Location,
    pub sites: Vec<Location>,
    pub site_count: usize,
    pub label: Option<Arc<CodeLabel>>,
    pub label_includes_detail: bool,
    pub display: CallDisplay,
}

#[derive(Debug, Clone, Default)]
pub struct CallDisplay {
    pub name: SharedString,
    pub detail: Option<SharedString>,
    pub path: Option<SharedString>,
    pub full_signature: SharedString,
    pub label_text: Option<SharedString>,
    pub separate_detail: Option<SharedString>,
    pub needs_tooltip: bool,
}

const BASE_MODAL_WIDTH: Rems = Rems(42.0);
// Each parent retains an entire response and its source evidence for Back.
// Alternating directions can revisit a valid edge indefinitely.
const MAX_CALL_HISTORY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, settings::RegisterSetting)]
pub struct CallHierarchySettings {
    pub modal_max_width: settings::ModalWidthContent,
}

impl Settings for CallHierarchySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let call_hierarchy = content.call_hierarchy.as_ref().unwrap();
        Self {
            modal_max_width: call_hierarchy.modal_max_width.unwrap(),
        }
    }
}

pub async fn fetch_calls(
    item: &CallHierarchyItem,
    project: &Entity<Project>,
    mode: CallHierarchyMode,
    cx: &mut AsyncWindowContext,
) -> Vec<Call> {
    let query = project.read_with(cx, |owner, cx| {
        if owner.is_local() {
            NavigationQuery::capture(project, &item.buffer, cx).map(Some)
        } else {
            Some(None)
        }
    });
    let Some(query) = query else {
        return Vec::new();
    };
    let Some(edges) = call_results::request(item, project, mode, cx)
        .await
        .log_err()
    else {
        return Vec::new();
    };
    let Some(mut batch) = cx
        .update(|_, cx| CallBatch::resolve(edges, &[item_location(item)], query.as_ref(), mode, cx))
        .log_err()
        .flatten()
    else {
        return Vec::new();
    };
    if batch.prepare_display(project, cx).await.log_err().is_none() {
        return Vec::new();
    }
    batch.calls
}

pub fn init(cx: &mut App) {
    cx.observe_new(CallHierarchyView::register).detach();
    cx.observe_new(type_hierarchy::register).detach();
}

pub struct CallHierarchyView {
    picker: Entity<Picker<CallHierarchyDelegate>>,
    _subscriptions: Vec<Subscription>,
}

impl CallHierarchyView {
    fn register(editor: &mut Editor, _: Option<&mut Window>, cx: &mut Context<Editor>) {
        if editor.mode().is_full() {
            let handle = cx.entity().downgrade();
            editor
                .register_action({
                    let handle = handle.clone();
                    move |_: &ShowIncomingCalls, window, cx| {
                        if let Some(editor) = handle.upgrade() {
                            toggle_call_hierarchy(editor, CallHierarchyMode::Incoming, window, cx);
                        }
                    }
                })
                .detach();
            editor
                .register_action(move |_: &ShowOutgoingCalls, window, cx| {
                    if let Some(editor) = handle.upgrade() {
                        toggle_call_hierarchy(editor, CallHierarchyMode::Outgoing, window, cx);
                    }
                })
                .detach();
        }
    }

    fn new(
        editor: Entity<Editor>,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        mode: CallHierarchyMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CallHierarchyView {
        let prev_scroll_position = editor.update(cx, |editor, cx| Some(editor.scroll_position(cx)));
        let project_subscription =
            cx.subscribe_in(&project, window, |view, _, event, window, cx| {
                view.check_source(window, cx);
                if let project::Event::LanguageServerBufferRegistered { buffer_id, .. } = event {
                    view.picker.update(cx, |picker, cx| {
                        let delegate = &mut picker.delegate;
                        let queried_buffer_registered = delegate
                            .queried_buffer
                            .as_ref()
                            .is_some_and(|buffer| buffer.read(cx).remote_id() == *buffer_id);
                        if !queried_buffer_registered || delegate.root_item.is_some() {
                            return;
                        }
                        match delegate.state {
                            FetchState::Loading => {
                                delegate.pending_refetch = Some(Refetch::AfterRegistration)
                            }
                            FetchState::NoSymbol => delegate.fetch_root(true, window, cx),
                            _ => {}
                        }
                    });
                }
            });
        let lsp_store_subscription = cx.subscribe_in(
            &project.read(cx).lsp_store(),
            window,
            |view, _, event, window, cx| {
                if let LspStoreEvent::LanguageServerRemoved(_) = event {
                    view.check_source(window, cx);
                }
                let LspStoreEvent::LanguageServerUpdate {
                    language_server_id,
                    message,
                    ..
                } = event
                else {
                    return;
                };
                view.picker.update(cx, |picker, cx| {
                    let delegate = &mut picker.delegate;
                    if delegate.root_item.is_some() {
                        return;
                    }
                    let ended_token = match message {
                        proto::update_language_server::Variant::WorkStart(
                            proto::LspWorkStart {
                                token: Some(token), ..
                            },
                        ) => {
                            delegate
                                .started_work
                                .push((*language_server_id, token.clone()));
                            return;
                        }
                        proto::update_language_server::Variant::WorkEnd(proto::LspWorkEnd {
                            token,
                        }) => token.as_ref(),
                        _ => return,
                    };
                    let started_index = delegate.started_work.iter().position(
                        |(started_server_id, started_token)| {
                            started_server_id == language_server_id
                                && Some(started_token) == ended_token
                        },
                    );
                    match started_index {
                        Some(index) => {
                            delegate.started_work.swap_remove(index);
                        }
                        None => {
                            if !delegate
                                .servers_finished_earlier_work
                                .contains(language_server_id)
                            {
                                delegate
                                    .servers_finished_earlier_work
                                    .push(*language_server_id);
                            }
                        }
                    }
                    if !delegate.can_retry_after_work(*language_server_id)
                        || !delegate.server_has_queried_buffer(*language_server_id, cx)
                        || !delegate.server_idle(*language_server_id, cx)
                    {
                        return;
                    }
                    match delegate.state {
                        FetchState::Loading => match &mut delegate.pending_refetch {
                            Some(Refetch::AfterServerWork(idle_servers)) => {
                                if !idle_servers.contains(language_server_id) {
                                    idle_servers.push(*language_server_id);
                                }
                            }
                            Some(Refetch::AfterRegistration) => {}
                            pending_refetch @ None => {
                                *pending_refetch =
                                    Some(Refetch::AfterServerWork(vec![*language_server_id]));
                            }
                        },
                        FetchState::NoSymbol => {
                            delegate.retried_servers.push(*language_server_id);
                            delegate.fetch_root(false, window, cx);
                        }
                        _ => {}
                    }
                });
            },
        );
        let mut subscriptions = vec![project_subscription, lsp_store_subscription];
        if project.read(cx).is_local() {
            subscriptions.push(
                cx.subscribe_in(&editor, window, |view, _, event, window, cx| {
                    if matches!(
                        event,
                        EditorEvent::BufferEdited
                            | EditorEvent::FileHandleChanged
                            | EditorEvent::SelectionsChanged { .. }
                    ) {
                        view.check_source(window, cx);
                    }
                }),
            );
            if let Some(workspace) = workspace.upgrade() {
                subscriptions.push(cx.subscribe_in(
                    &workspace,
                    window,
                    |view, _, event, window, cx| {
                        if matches!(event, workspace::Event::ActiveItemChanged) {
                            view.check_source(window, cx);
                        }
                    },
                ));
            }
            if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
                subscriptions.push(cx.subscribe_in(
                    &trust,
                    window,
                    |view, _, _: &TrustedWorktreesEvent, window, cx| {
                        view.check_source(window, cx);
                    },
                ));
            }
        }

        let preview = project
            .read(cx)
            .is_local()
            .then(|| picker_preview::editor_preview(project.clone(), window, cx));
        let delegate = CallHierarchyDelegate::new(
            cx.entity().downgrade(),
            editor,
            project,
            workspace,
            mode,
            prev_scroll_position,
            cx.focus_handle(),
            preview.clone(),
        );
        let modal_width = CallHierarchySettings::get_global(cx)
            .modal_max_width
            .to_pixels(
                BASE_MODAL_WIDTH.to_pixels(window.rem_size()),
                window.viewport_size().width,
            );
        let picker = cx.new(|cx| {
            let picker = match preview {
                Some(preview) => Picker::uniform_list_with_preview(delegate, preview, window, cx),
                None => Picker::uniform_list(delegate, window, cx),
            };
            picker
                .initial_width(Rems::from_pixels(modal_width, window))
                .show_scrollbar(true)
                .max_height(Rems::from_pixels(
                    window.viewport_size().height * 0.75,
                    window,
                ))
        });
        let picker_focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, cx| {
            picker.delegate.modal_width = modal_width;
            picker.delegate.focus_handle = picker_focus_handle;
            picker.delegate.fetch_root(true, window, cx);
        });

        CallHierarchyView {
            picker,
            _subscriptions: subscriptions,
        }
    }

    fn check_source(&self, window: &mut Window, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
            if picker.delegate.query.is_some() && !picker.delegate.current(cx) {
                picker.delegate.invalidate(window, cx);
                picker.refresh_placeholder(window, cx);
                picker.refresh(window, cx);
            }
        });
    }

    fn set_mode(&mut self, mode: CallHierarchyMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.read(cx).delegate.mode == mode {
            cx.emit(DismissEvent);
            return;
        }
        self.picker.update(cx, |picker, cx| {
            picker.delegate.mode = mode;
            if picker.delegate.root_item.is_some() {
                picker.delegate.load_calls(window, cx);
                picker.set_query("", window, cx);
                picker.refresh(window, cx);
            }
            picker.refresh_placeholder(window, cx);
        });
        cx.notify();
    }

    fn change_projection(&self, scope: bool, window: &mut Window, cx: &mut App) {
        self.picker.update(cx, |picker, cx| {
            let delegate = &mut picker.delegate;
            if delegate.root_item.is_none()
                || delegate.query.is_none()
                || delegate.state != FetchState::Loaded
            {
                return;
            }
            if !delegate.current(cx) {
                delegate.invalidate(window, cx);
                picker.refresh(window, cx);
                return;
            }
            if scope {
                delegate.projection.scope = match delegate.projection.scope {
                    NavigationScope::Project => NavigationScope::Worktree,
                    NavigationScope::Worktree => NavigationScope::File,
                    NavigationScope::File => NavigationScope::Project,
                };
            } else {
                delegate.projection.split = !delegate.projection.split;
            }
            delegate.rebuild_rows(cx);
            picker.refresh(window, cx);
        });
    }
}

impl Focusable for CallHierarchyView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for CallHierarchyView {}

impl ModalView for CallHierarchyView {
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.restore_editor(window, cx);
            picker.delegate.prev_scroll_position = None;
            picker.delegate.filter_generation += 1;
            if picker.delegate.state != FetchState::Loaded {
                picker.delegate.fetch_task = None;
                workspace::deregister_reopenable_picker(&picker.focus_handle(cx), cx);
            }
        });
        DismissDecision::Dismiss(true)
    }
}

impl Render for CallHierarchyView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A loaded picker may be retained for Reopen Last Picker. Its former
        // filter was cancelled on dismissal, even if its text did not change.
        if self.picker.read(cx).delegate.prev_scroll_position.is_none() {
            self.picker.update(cx, |picker, cx| {
                picker.delegate.prev_scroll_position = Some(
                    picker
                        .delegate
                        .editor
                        .update(cx, |editor, cx| editor.scroll_position(cx)),
                );
                picker.refresh(window, cx);
            });
        }
        v_flex()
            .key_context("CallHierarchyPicker")
            .on_action(cx.listener(|view, _: &ShowIncomingCalls, window, cx| {
                view.set_mode(CallHierarchyMode::Incoming, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ShowOutgoingCalls, window, cx| {
                view.set_mode(CallHierarchyMode::Outgoing, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ToggleDirection, window, cx| {
                let mode = view.picker.read(cx).delegate.mode.opposite();
                view.set_mode(mode, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ToggleCallSites, window, cx| {
                view.change_projection(false, window, cx);
            }))
            .on_action(cx.listener(|view, _: &CycleCallScope, window, cx| {
                view.change_projection(true, window, cx);
            }))
            .on_action(cx.listener(|view, _: &PinCallSites, window, cx| {
                if let Some((workspace, title, results)) =
                    view.picker.read(cx).delegate.pin_selection(cx)
                {
                    cx.emit(DismissEvent);
                    semantic_results::pin(&workspace, title, results, window, cx);
                }
            }))
            .child(self.picker.clone())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CallRow {
    group: usize,
    site: Option<usize>,
}

#[derive(Default)]
struct Projection {
    scope: NavigationScope,
    split: bool,
    selected: Option<CallRow>,
    filter: String,
}

struct Parent {
    root: Option<CallHierarchyItem>,
    mode: CallHierarchyMode,
    projection: Projection,
    calls: Vec<Call>,
    results: Option<NavigationResults>,
}

pub struct CallHierarchyDelegate {
    view: WeakEntity<CallHierarchyView>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    editor: Entity<Editor>,
    mode: CallHierarchyMode,
    state: FetchState,
    fetch_task: Option<Task<()>>,
    root_item: Option<CallHierarchyItem>,
    root_stack: Vec<Parent>,
    query: Option<NavigationQuery>,
    source_position: Option<language::Anchor>,
    results: Option<NavigationResults>,
    subscriptions: Vec<Subscription>,
    projection: Projection,
    rows: Vec<CallRow>,
    preview: Option<Arc<dyn picker::PreviewBackend>>,
    fetch_generation: usize,
    filter_generation: usize,
    prev_scroll_position: Option<Point<ScrollOffset>>,
    focus_handle: FocusHandle,
    queried_buffer: Option<Entity<Buffer>>,
    retried_servers: Vec<LanguageServerId>,
    started_work: Vec<(LanguageServerId, proto::ProgressToken)>,
    servers_finished_earlier_work: Vec<LanguageServerId>,
    pending_refetch: Option<Refetch>,
    modal_width: Pixels,
    calls: Vec<Call>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl CallHierarchyDelegate {
    fn new(
        view: WeakEntity<CallHierarchyView>,
        editor: Entity<Editor>,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        mode: CallHierarchyMode,
        prev_scroll_position: Option<Point<ScrollOffset>>,
        focus_handle: FocusHandle,
        preview: Option<Arc<dyn picker::PreviewBackend>>,
    ) -> Self {
        Self {
            view,
            workspace,
            project,
            editor,
            mode,
            state: FetchState::Loading,
            fetch_task: None,
            root_item: None,
            root_stack: Vec::new(),
            query: None,
            source_position: None,
            results: None,
            subscriptions: Vec::new(),
            projection: Projection::default(),
            rows: Vec::new(),
            preview,
            fetch_generation: 0,
            filter_generation: 0,
            prev_scroll_position,
            focus_handle,
            queried_buffer: None,
            retried_servers: Vec::new(),
            started_work: Vec::new(),
            servers_finished_earlier_work: Vec::new(),
            pending_refetch: None,
            modal_width: Pixels::ZERO,
            calls: Vec::new(),
            candidates: Arc::new(Vec::new()),
            matches: Vec::new(),
            selected_index: 0,
        }
    }

    fn fetch_root(&mut self, arm: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.pending_refetch = None;
        if arm {
            self.retried_servers.clear();
            self.servers_finished_earlier_work.clear();
        }
        let editor = self.editor.read(cx);
        let Some((buffer, position)) = editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
        else {
            self.state = FetchState::NoSymbol;
            cx.notify();
            return;
        };
        if self.source_position.is_some() && !self.same_cursor(cx) {
            self.invalidate(window, cx);
            return;
        }
        if self.project.read(cx).is_local() {
            let Some(query) = NavigationQuery::capture(&self.project, &buffer, cx) else {
                self.state = FetchState::Unavailable;
                cx.notify();
                return;
            };
            self.query = Some(query);
        }
        self.queried_buffer = Some(buffer.clone());
        self.source_position = Some(position);
        self.state = FetchState::Loading;
        cx.notify();
        let prepare = if self.query.is_some() {
            let position = position.to_point_utf16(buffer.read(cx));
            self.project.read(cx).lsp_store().update(cx, |store, cx| {
                store.prepare_call_hierarchy_with_status(&buffer, position, cx)
            })
        } else {
            let task = self.project.update(cx, |project, cx| {
                project.prepare_call_hierarchy(&buffer, position, cx)
            });
            cx.background_spawn(async move {
                Ok(CallHierarchyResponse {
                    items: task.await?.unwrap_or_default(),
                    omitted: 0,
                })
            })
        };
        self.fetch_task = Some(cx.spawn_in(window, async move |picker, cx| {
            let response = prepare.await;
            picker
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    if !delegate.current(cx) {
                        delegate.invalidate(window, cx);
                        return;
                    }
                    let response = match response {
                        Ok(response) => response,
                        Err(error) => {
                            delegate.state = FetchState::request_error(&error);
                            cx.notify();
                            return;
                        }
                    };
                    if response.items.is_empty() && response.omitted == 0 {
                        delegate.retry_empty(window, cx);
                        return;
                    }
                    delegate.pending_refetch = None;
                    let edges = CallHierarchyResponse {
                        items: response
                            .items
                            .into_iter()
                            .map(|item| (item, Vec::new()))
                            .collect(),
                        omitted: response.omitted,
                    };
                    let Some(mut batch) =
                        CallBatch::resolve(edges, &[], delegate.query.as_ref(), delegate.mode, cx)
                    else {
                        delegate.invalidate(window, cx);
                        return;
                    };
                    if (batch.calls.len() == 1 || delegate.query.is_none())
                        && let Some(root) = batch.calls.first()
                        && batch
                            .results
                            .as_ref()
                            .is_none_or(|results| results.omitted() == 0)
                    {
                        delegate.root_item = Some(root.item.clone());
                        delegate.results = batch.results;
                        delegate.load_calls(window, cx);
                    } else {
                        for call in &mut batch.calls {
                            call.display = compute_call_display(call, cx);
                        }
                        delegate.apply_batch(batch, window, cx);
                        picker.refresh(window, cx);
                    }
                    picker.refresh_placeholder(window, cx);
                })
                .ok();
        }));
    }

    fn retry_empty(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.state = FetchState::NoSymbol;
        match self.pending_refetch.take() {
            Some(Refetch::AfterRegistration) => self.fetch_root(true, window, cx),
            Some(Refetch::AfterServerWork(idle_servers)) => {
                let still_idle = idle_servers
                    .into_iter()
                    .filter(|server_id| self.server_idle(*server_id, cx))
                    .collect::<Vec<_>>();
                if !still_idle.is_empty() {
                    self.retried_servers.extend(still_idle);
                    self.fetch_root(false, window, cx);
                }
            }
            None => {}
        }
        cx.notify();
    }

    fn server_has_queried_buffer(&self, server_id: LanguageServerId, cx: &App) -> bool {
        let Some(buffer) = self.queried_buffer.as_ref() else {
            return false;
        };
        self.project
            .read(cx)
            .lsp_store()
            .read(cx)
            .relevant_server_ids_for_capability_check(buffer, cx)
            .contains(&server_id)
    }

    fn server_idle(&self, server_id: LanguageServerId, cx: &App) -> bool {
        let lsp_store = self.project.read(cx).lsp_store();
        !lsp_store
            .read(cx)
            .language_server_statuses()
            .any(|(status_server_id, status)| {
                status_server_id == server_id && !status.pending_work.is_empty()
            })
    }

    fn can_retry_after_work(&self, server_id: LanguageServerId) -> bool {
        let retries = self
            .retried_servers
            .iter()
            .filter(|retried_server_id| **retried_server_id == server_id)
            .count();
        let allowed_retries =
            1 + usize::from(self.servers_finished_earlier_work.contains(&server_id));
        retries < allowed_retries
    }

    fn same_cursor(&self, cx: &App) -> bool {
        let editor = self.editor.read(cx);
        editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
            .is_some_and(|(buffer, position)| {
                self.queried_buffer.as_ref() == Some(&buffer)
                    && self.source_position == Some(position)
            })
    }

    fn current(&self, cx: &App) -> bool {
        if self.state == FetchState::Stale {
            return false;
        }
        self.query.as_ref().is_none_or(|query| {
            self.same_cursor(cx)
                && self.workspace.upgrade().is_some_and(|workspace| {
                    let workspace = workspace.read(cx);
                    workspace.project() == &self.project
                        && workspace.active_item_as::<Editor>(cx).as_ref() == Some(&self.editor)
                })
                && query.current(cx)
                && self
                    .results
                    .as_ref()
                    .is_none_or(|results| results.current(cx))
                && self.root_stack.iter().all(|parent| {
                    parent
                        .results
                        .as_ref()
                        .is_none_or(|results| results.current(cx))
                })
        })
    }

    fn clear_rows(&mut self, cx: &mut Context<Picker<Self>>) {
        self.filter_generation += 1;
        self.calls.clear();
        self.rows.clear();
        self.candidates = Arc::default();
        self.matches.clear();
        self.selected_index = 0;
        self.projection.selected = None;
        if let Some(preview) = &self.preview {
            preview.clear(cx);
        }
        self.editor.update(cx, |editor, _| {
            editor.clear_row_highlights::<CallHierarchyPreview>()
        });
        cx.notify();
    }

    fn invalidate(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.state = FetchState::Stale;
        self.fetch_task = None;
        self.pending_refetch = None;
        self.root_item = None;
        self.root_stack.clear();
        self.query = None;
        self.results = None;
        self.subscriptions.clear();
        self.clear_rows(cx);
        self.restore_editor(window, cx);
        workspace::deregister_reopenable_picker(&self.focus_handle, cx);
    }

    fn load_calls(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(item) = self.root_item.clone() else {
            return;
        };
        if !self.current(cx) {
            self.invalidate(window, cx);
            return;
        }
        self.state = FetchState::Loading;
        self.clear_rows(cx);
        let project = self.project.clone();
        let mode = self.mode;
        let query = self.query.clone();
        let route = self
            .root_stack
            .iter()
            .filter_map(|parent| parent.root.as_ref().map(item_location))
            .chain(std::iter::once(item_location(&item)))
            .collect::<Vec<_>>();
        self.fetch_generation += 1;
        let generation = self.fetch_generation;
        self.fetch_task = Some(cx.spawn_in(window, async move |picker, cx| {
            let fetch = async {
                let edges = call_results::request(&item, &project, mode, cx)
                    .await
                    .map_err(|error| FetchState::request_error(&error))?;
                let mut batch = cx
                    .update(|_, cx| CallBatch::resolve(edges, &route, query.as_ref(), mode, cx))
                    .ok()
                    .flatten()
                    .ok_or(FetchState::Stale)?;
                batch
                    .prepare_display(&project, cx)
                    .await
                    .map_err(|_| FetchState::Stale)?;
                Ok(batch)
            }
            .await;
            picker
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    if delegate.fetch_generation != generation || delegate.mode != mode {
                        return;
                    }
                    if !delegate.current(cx) || matches!(fetch, Err(FetchState::Stale)) {
                        delegate.invalidate(window, cx);
                    } else {
                        match fetch {
                            Ok(batch) => delegate.apply_batch(batch, window, cx),
                            Err(state) => delegate.state = state,
                        }
                    }
                    picker.refresh_placeholder(window, cx);
                    picker.refresh(window, cx);
                    cx.notify();
                })
                .ok();
        }));
    }

    fn apply_batch(
        &mut self,
        mut batch: CallBatch,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        measure_labels(&mut batch.calls, self.modal_width, window, cx);
        self.calls = batch.calls;
        self.results = batch.results;
        self.state = FetchState::Loaded;
        self.watch_results(window, cx);
        self.rebuild_rows(cx);
    }

    fn watch_results(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.subscriptions.clear();
        let Some(locations) = self
            .results
            .as_ref()
            .and_then(|results| results.checked(cx))
        else {
            return;
        };
        let mut seen = HashSet::new();
        for location in locations {
            if !seen.insert(location.buffer.entity_id()) {
                continue;
            }
            self.subscriptions.push(cx.subscribe_in(
                &location.buffer,
                window,
                |picker, _, event, window, cx| {
                    if matches!(
                        event,
                        BufferEvent::Edited { .. }
                            | BufferEvent::LanguageChanged(_)
                            | BufferEvent::FileHandleChanged
                    ) {
                        picker.delegate.invalidate(window, cx);
                        picker.refresh_placeholder(window, cx);
                        picker.refresh(window, cx);
                    }
                },
            ));
        }
    }

    fn rebuild_rows(&mut self, cx: &App) {
        self.rows.clear();
        let mut candidates = Vec::new();
        for (group, call) in self.calls.iter().enumerate() {
            let mut add = |target: &Location, site: Option<usize>| {
                if self
                    .results
                    .as_ref()
                    .is_none_or(|results| results.in_scope(target, self.projection.scope, cx))
                {
                    candidates.push(StringMatchCandidate::new(self.rows.len(), &call.item.name));
                    self.rows.push(CallRow { group, site });
                }
            };
            if self.projection.split {
                for (site, location) in call.sites.iter().enumerate() {
                    add(location, Some(site));
                }
            } else {
                add(&call.target, None);
            }
        }
        self.candidates = Arc::new(candidates);
    }

    fn row(&self, index: usize) -> Option<CallRow> {
        let entry = self.matches.get(index)?;
        self.rows.get(entry.candidate_id).copied()
    }

    fn selected_call(&self) -> Option<&Call> {
        self.calls.get(self.row(self.selected_index)?.group)
    }

    fn target(&self, row: CallRow) -> Option<&Location> {
        let call = self.calls.get(row.group)?;
        match row.site {
            Some(index) => call.sites.get(index),
            None => Some(&call.target),
        }
    }

    fn selected_target(&self) -> Option<&Location> {
        self.target(self.row(self.selected_index)?)
    }

    fn recursive(&self, item: &CallHierarchyItem) -> bool {
        // A direction change can follow the same edge back. Only a contiguous
        // path in one direction can demonstrate a cycle.
        let ancestors = self
            .root_stack
            .iter()
            .rev()
            .take_while(|parent| parent.mode == self.mode)
            .filter_map(|parent| parent.root.as_ref());
        self.root_item
            .iter()
            .chain(ancestors)
            .any(|root| same_item(root, item))
    }

    fn expand_selected(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) -> bool {
        if !self.current(cx) {
            self.invalidate(window, cx);
            return false;
        }
        let Some(call) = self.selected_call() else {
            return false;
        };
        if self.root_stack.len() >= MAX_CALL_HISTORY || self.recursive(&call.item) {
            return false;
        }
        let root = call.item.clone();
        let next = Projection {
            scope: self.projection.scope,
            split: self.projection.split,
            ..Projection::default()
        };
        self.root_stack.push(Parent {
            root: self.root_item.replace(root),
            mode: self.mode,
            projection: std::mem::replace(&mut self.projection, next),
            calls: std::mem::take(&mut self.calls),
            results: self.results.take(),
        });
        self.load_calls(window, cx);
        true
    }

    fn collapse_to_parent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        if !self.current(cx) {
            self.invalidate(window, cx);
            return None;
        }
        let parent = self.root_stack.pop()?;
        self.fetch_task = None;
        self.fetch_generation += 1;
        self.root_item = parent.root;
        self.mode = parent.mode;
        self.projection = parent.projection;
        self.calls = parent.calls;
        self.results = parent.results;
        self.state = FetchState::Loaded;
        self.watch_results(window, cx);
        self.rebuild_rows(cx);
        // The text editor can elide a same-value set_query. Refresh explicitly
        // so that returning between two unfiltered levels also restores focus.
        cx.defer_in(window, |picker, window, cx| {
            picker.refresh_placeholder(window, cx);
            picker.refresh(window, cx);
        });
        Some(self.projection.filter.clone())
    }

    fn filtered_sites<'a>(
        &'a self,
        results: &'a NavigationResults,
        cx: &'a App,
    ) -> impl Iterator<Item = (&'a Call, &'a Location)> {
        self.matches
            .iter()
            .filter_map(|entry| {
                let row = self.rows.get(entry.candidate_id)?;
                let call = self.calls.get(row.group)?;
                let sites = match row.site {
                    Some(site) => std::slice::from_ref(call.sites.get(site)?),
                    None => call.sites.as_slice(),
                };
                Some((call, sites))
            })
            .flat_map(|(call, sites)| sites.iter().map(move |site| (call, site)))
            .filter(|(_, site)| results.in_scope(site, self.projection.scope, cx))
    }

    fn pin_selection(
        &self,
        cx: &App,
    ) -> Option<(Entity<Workspace>, SharedString, NavigationResults)> {
        let workspace = self.workspace.upgrade()?;
        let root = self.root_item.as_ref()?;
        let results = self.results.as_ref()?;
        if !semantic_results::available(cx) || !self.current(cx) {
            return None;
        }
        let mut declarations = self
            .root_stack
            .iter()
            .filter_map(|parent| parent.root.as_ref().map(item_location))
            .chain(std::iter::once(item_location(root)))
            .collect::<HashSet<_>>();
        let mut sites = Vec::new();
        for (call, site) in self.filtered_sites(results, cx) {
            declarations.insert(item_location(&call.item));
            sites.push(site.clone());
        }
        if sites.is_empty() {
            return None;
        }
        let evidence = results.select(declarations, cx)?;
        let selected = results
            .select(sites, cx)?
            .with_guard(move |cx| evidence.current(cx));
        let title = format!("{} · {}", self.mode.title(), root.name);
        Some((workspace, title.into(), selected))
    }

    fn remember_selection(&mut self, index: usize) {
        self.selected_index = index;
        if let Some(row) = self.row(index)
            && (row.site.is_some()
                || self
                    .projection
                    .selected
                    .is_none_or(|selected| selected.group != row.group))
        {
            self.projection.selected = Some(row);
        }
    }

    fn apply_matches(&mut self, matches: Vec<StringMatch>, cx: &mut Context<Picker<Self>>) {
        self.matches = matches;
        let restored = self.projection.selected.and_then(|selected| {
            self.matches.iter().position(|entry| {
                self.rows.get(entry.candidate_id).is_some_and(|row| {
                    row.group == selected.group
                        && (row.site.is_none()
                            || selected.site.is_none()
                            || row.site == selected.site)
                })
            })
        });
        self.remember_selection(restored.unwrap_or_default());
        if self.state == FetchState::Loaded {
            self.preview_selected(cx);
        }
        cx.notify();
    }

    fn preview_selected(&self, cx: &mut Context<Picker<Self>>) {
        let location = self.selected_target();
        self.editor.update(cx, |editor, cx| {
            editor.clear_row_highlights::<CallHierarchyPreview>();
            let Some(location) = location else {
                return;
            };
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let Some(buffer_snapshot) = snapshot.as_singleton() else {
                return;
            };
            if buffer_snapshot.remote_id() != location.buffer.read(cx).remote_id() {
                return;
            }
            let Some(start) = snapshot.anchor_in_buffer(location.range.start) else {
                return;
            };
            let Some(end) = snapshot.anchor_in_buffer(location.range.end) else {
                return;
            };
            editor.highlight_rows::<CallHierarchyPreview>(
                start..end,
                |cx| cx.theme().colors().editor_highlighted_line_background,
                RowHighlightOptions {
                    autoscroll: true,
                    ..RowHighlightOptions::default()
                },
                cx,
            );
            editor.request_autoscroll(Autoscroll::center(), cx);
        });
    }

    fn restore_editor(&self, window: &mut Window, cx: &mut App) {
        let scroll_position = self.prev_scroll_position;
        self.editor.update(cx, |editor, cx| {
            editor.clear_row_highlights::<CallHierarchyPreview>();
            if let Some(scroll_position) = scroll_position {
                editor.set_scroll_position(scroll_position, window, cx);
            }
        });
    }
}

impl PickerDelegate for CallHierarchyDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "call hierarchy"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        if self.root_item.is_none() && self.state == FetchState::Loaded {
            return ui::t("Choose a call hierarchy root…").into();
        }
        match (&self.root_item, self.mode) {
            (Some(root), CallHierarchyMode::Incoming) => {
                Arc::from(ui::t("Search calls to `{}`...").replace("{}", &root.name))
            }
            (Some(root), CallHierarchyMode::Outgoing) => {
                Arc::from(ui::t("Search calls from `{}`...").replace("{}", &root.name))
            }
            (None, CallHierarchyMode::Incoming) => Arc::from(ui::t("Search incoming calls...")),
            (None, CallHierarchyMode::Outgoing) => Arc::from(ui::t("Search outgoing calls...")),
        }
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(SharedString::new_static(match self.state {
            FetchState::Loading => ui::t("Fetching call hierarchy…"),
            FetchState::NoSymbol => ui::t("No callable symbol under the cursor"),
            FetchState::Failed => ui::t("Call hierarchy request failed"),
            FetchState::Cancelled => ui::t("Call hierarchy request cancelled"),
            FetchState::Stale => ui::t("Call hierarchy is no longer current"),
            FetchState::Unavailable => ui::t("Call hierarchy unavailable"),
            FetchState::Loaded => {
                if self.calls.is_empty()
                    && self
                        .results
                        .as_ref()
                        .is_some_and(|results| results.omitted() > 0)
                {
                    ui::t("Some calls could not be verified")
                } else if self.calls.is_empty() {
                    match self.mode {
                        CallHierarchyMode::Incoming => ui::t("No incoming calls found"),
                        CallHierarchyMode::Outgoing => ui::t("No outgoing calls found"),
                    }
                } else if self.rows.is_empty() {
                    ui::t("No call sites in this scope")
                } else {
                    ui::t("No matches")
                }
            }
        }))
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if !self.current(cx) {
            self.invalidate(window, cx);
            return;
        }
        self.remember_selection(ix);
        self.preview_selected(cx);
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<picker::PreviewUpdate> {
        let target = self.selected_target()?;
        if !self.current(cx) {
            return None;
        }
        let buffer = target.buffer.read(cx);
        Some(picker::PreviewUpdate::from_buffer(
            target.buffer.clone(),
            picker::MatchLocation {
                anchor_range: target.range.clone(),
                range: target.range.start.to_offset(buffer)..target.range.end.to_offset(buffer),
            },
        ))
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.filter_generation += 1;
        if self.state != FetchState::Loaded {
            self.matches.clear();
            return Task::ready(());
        }
        if !self.current(cx) {
            self.invalidate(window, cx);
            return Task::ready(());
        }
        if self.projection.filter != query {
            self.projection.selected = None;
            self.projection.filter = query.clone();
        }
        if query.is_empty() {
            self.apply_matches(identity_matches(self.rows.len()), cx);
            return Task::ready(());
        }
        self.matches.clear();
        self.preview_selected(cx);
        let generation = self.filter_generation;
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let mut matches = fuzzy::match_strings(
                candidates.as_slice(),
                &query,
                true,
                true,
                candidates.len(),
                &AtomicBool::new(false),
                executor,
            )
            .await;
            // The fuzzy matcher breaks ties by descending candidate id, which
            // otherwise reverses all of the sites of the very same caller.
            matches.sort_unstable_by(|left, right| {
                right
                    .score
                    .total_cmp(&left.score)
                    .then_with(|| left.candidate_id.cmp(&right.candidate_id))
            });
            picker
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    if generation != delegate.filter_generation {
                        return;
                    }
                    if !delegate.current(cx) {
                        delegate.invalidate(window, cx);
                        return;
                    }
                    delegate.apply_matches(matches, cx);
                })
                .ok();
        })
    }

    fn confirm_update_query(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        if self.root_item.is_none() && self.state == FetchState::Loaded {
            self.select_child(window, cx)
        } else {
            None
        }
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if !self.current(cx) {
            self.invalidate(window, cx);
            return;
        }
        if matches!(self.state, FetchState::Failed | FetchState::Cancelled) {
            if self.root_item.is_some() {
                self.load_calls(window, cx);
            } else {
                self.fetch_root(true, window, cx);
            }
            return;
        }
        let Some(target) = self.selected_target().cloned() else {
            return;
        };
        if self.root_item.is_none() {
            return;
        }
        self.restore_editor(window, cx);
        self.prev_scroll_position = None;
        let results = self.results.clone();
        self.editor
            .update(cx, |editor, cx| match results {
                Some(results) => {
                    editor.open_semantic_location(target, results, secondary, window, cx)
                }
                None => editor.open_location(target, secondary, window, cx),
            })
            .detach_and_log_err(cx);
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.restore_editor(window, cx);
        self.view.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn select_child(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        self.expand_selected(window, cx).then(String::new)
    }

    fn select_parent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        self.collapse_to_parent(window, cx)
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let button = |id, icon, label: &'static str, action: &dyn Action| {
            let tooltip_action = action.boxed_clone();
            let action = action.boxed_clone();
            let focus = self.focus_handle.clone();
            IconButton::toolbar(id, icon, label)
                .tooltip(move |_, cx| {
                    Tooltip::for_action_in(label, tooltip_action.as_ref(), &focus, cx)
                })
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };
        let loaded = self.state == FetchState::Loaded;
        let local = loaded && self.query.is_some() && self.root_item.is_some();
        let recursive = self
            .selected_call()
            .is_some_and(|call| self.recursive(&call.item));
        let depth_limit =
            self.root_stack.len() >= MAX_CALL_HISTORY && self.selected_call().is_some();
        let partial = self
            .results
            .as_ref()
            .is_some_and(|results| results.omitted() > 0);
        let (scope, icon) = match self.projection.scope {
            NavigationScope::Project => (ui::t("Project"), IconName::FileTree),
            NavigationScope::Worktree => (ui::t("Worktree"), IconName::Folder),
            NavigationScope::File => (ui::t("Current File"), IconName::File),
        };
        let expand = match self.mode {
            CallHierarchyMode::Incoming => ui::t("Show Callers"),
            CallHierarchyMode::Outgoing => ui::t("Show Callees"),
        };
        let direction = self.mode.title();
        let label = if local {
            format!("{direction} · {scope}")
        } else {
            direction.to_owned()
        };
        let site_label = if self.projection.split {
            ui::t("Group Call Sites")
        } else {
            ui::t("Show Call Sites")
        };
        let can_pin = local
            && semantic_results::available(cx)
            && self
                .results
                .as_ref()
                .is_some_and(|results| self.filtered_sites(results, cx).next().is_some());
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .p_1p5()
                .gap_0p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when(partial || depth_limit, |this| {
                    this.child(
                        Icon::new(IconName::CircleAlert)
                            .color(Color::Warning)
                            .size(IconSize::Small),
                    )
                })
                .child(
                    div().min_w_0().flex_1().pl_1().child(
                        Label::new(if depth_limit {
                            ui::t("Analysis depth or complexity limit reached").to_owned()
                        } else if partial {
                            ui::t("Some calls could not be verified").to_owned()
                        } else {
                            label
                        })
                        .size(LabelSize::Small)
                        .color(if partial || depth_limit {
                            Color::Warning
                        } else {
                            Color::Muted
                        })
                        .truncate(),
                    ),
                )
                .when(!self.root_stack.is_empty(), |this| {
                    this.child(button(
                        "collapse-call",
                        IconName::ArrowLeft,
                        ui::t("Back"),
                        &menu::SelectParent,
                    ))
                })
                .when(self.selected_call().is_some(), |this| {
                    this.child(
                        button(
                            "expand-call",
                            IconName::ArrowRight,
                            if depth_limit {
                                ui::t("Analysis depth or complexity limit reached")
                            } else if recursive {
                                ui::t("Recursive call")
                            } else {
                                expand
                            },
                            &menu::SelectChild,
                        )
                        .disabled(recursive || depth_limit),
                    )
                })
                .when(
                    matches!(self.state, FetchState::Failed | FetchState::Cancelled),
                    |this| {
                        this.child(button(
                            "retry-call",
                            IconName::HistoryRerun,
                            ui::t("Retry"),
                            &menu::Confirm,
                        ))
                    },
                )
                .when(
                    !matches!(self.state, FetchState::Stale | FetchState::Unavailable),
                    |this| {
                        this.child(button(
                            "toggle-direction",
                            IconName::ArrowRightLeft,
                            ui::t("Switch Direction"),
                            &ToggleDirection,
                        ))
                    },
                )
                .when(local, |this| {
                    this.child(button(
                        "call-scope",
                        icon,
                        ui::t("Change Call Scope"),
                        &CycleCallScope,
                    ))
                    .child(
                        button(
                            "toggle-call-sites",
                            IconName::ListNumbered,
                            site_label,
                            &ToggleCallSites,
                        )
                        .toggle_state(self.projection.split),
                    )
                })
                .when(loaded && self.preview.is_some(), |this| {
                    this.child(button(
                        "call-preview",
                        IconName::Eye,
                        ui::t("Preview"),
                        &picker::TogglePreview,
                    ))
                })
                .when(local && semantic_results::available(cx), |this| {
                    this.child(
                        button(
                            "pin-call-sites",
                            IconName::Pin,
                            ui::t("Pin Call Sites"),
                            &PinCallSites,
                        )
                        .disabled(!can_pin),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let mat = self.matches.get(ix)?;
        let row = self.rows.get(mat.candidate_id)?;
        let call = self.calls.get(row.group)?;

        let (name_styled, detail_styled) = render_item(call, mat.ranges(), cx);
        let tooltip_label = call.label.clone().zip(call.display.label_text.clone());
        let tooltip_max_width = self.modal_width;
        let full_signature = call.display.full_signature.clone();
        let full_path = if row.site.is_some() {
            let target = self.target(*row)?;
            let buffer = target.buffer.read(cx);
            let point = target.range.start.to_point_utf16(buffer);
            call_display_path(buffer, cx).map(|path| {
                SharedString::from(format!(
                    "{}:{}:{}",
                    path.display(),
                    point.row + 1,
                    point.column + 1
                ))
            })
        } else if self.root_item.is_none() {
            let server = self
                .project
                .read(cx)
                .lsp_store()
                .read(cx)
                .language_server_for_id(call.item.server_id)
                .map(|server| server.name().0.to_string())
                .unwrap_or_default();
            call.display.path.as_ref().map(|path| {
                SharedString::from(format!(
                    "{} · {server} #{} · {path}",
                    row.group + 1,
                    call.item.server_id.0
                ))
            })
        } else {
            call.display.path.clone()
        };
        let separate_detail = call.display.separate_detail.clone();

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .text_ui(cx)
                        .child(
                            h_flex()
                                .gap_1()
                                .overflow_x_hidden()
                                .text_size(ThemeSettings::get_global(cx).buffer_font_size(cx))
                                .child(name_styled)
                                .children(detail_styled)
                                .when(self.recursive(&call.item), |this| {
                                    this.child(
                                        Label::new(ui::t("Recursive call"))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                })
                                .when(self.root_item.is_some() && call.sites.is_empty(), |this| {
                                    this.child(
                                        Label::new(ui::t("Declaration only"))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                }),
                        )
                        .children(full_path.clone().map(|path| {
                            Label::new(path)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate()
                        })),
                )
                .when(
                    call.display.needs_tooltip || row.site.is_some() || self.root_item.is_none(),
                    |this| {
                        this.tooltip(move |_window, cx| {
                            AnyView::from(cx.new(|_| CallSignatureTooltip {
                                label: tooltip_label.clone(),
                                full_signature: full_signature.clone(),
                                separate_detail: separate_detail.clone(),
                                path: full_path.clone(),
                                max_width: tooltip_max_width,
                            }))
                        })
                    },
                ),
        )
    }
}

struct CallSignatureTooltip {
    label: Option<(Arc<CodeLabel>, SharedString)>,
    full_signature: SharedString,
    separate_detail: Option<SharedString>,
    path: Option<SharedString>,
    max_width: Pixels,
}

impl Render for CallSignatureTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut signature_style = buffer_text_style(cx);
        signature_style.line_height =
            relative(ThemeSettings::get_global(cx).buffer_line_height.value());
        let separate_detail = self.separate_detail.clone();
        let signature = match &self.label {
            Some((label, label_text)) => StyledText::new(label_text)
                .with_default_highlights(
                    &signature_style,
                    cx.theme().syntax().resolve_runs(&label.runs),
                )
                .into_any_element(),
            None => div().child(self.full_signature.clone()).into_any_element(),
        };
        let buffer_font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
        let max_width = self.max_width;
        let path = self.path.clone();
        let detail_styled = separate_detail.map(|detail| {
            let mut detail_style = signature_style.clone();
            detail_style.color = cx.theme().colors().text_muted;
            StyledText::new(detail).with_default_highlights(&detail_style, std::iter::empty())
        });

        tooltip_container(cx, move |el, _| {
            el.max_w(max_width)
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .text_size(buffer_font_size)
                        .child(div().min_w_0().max_w(max_width).child(signature))
                        .children(
                            detail_styled
                                .map(|detail| div().min_w_0().max_w(max_width).child(detail)),
                        ),
                )
                .children(
                    path.map(|path| Label::new(path).size(LabelSize::Small).color(Color::Muted)),
                )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Refetch {
    AfterRegistration,
    AfterServerWork(Vec<LanguageServerId>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchState {
    Loading,
    NoSymbol,
    Loaded,
    Failed,
    Cancelled,
    Unavailable,
    Stale,
}

impl FetchState {
    fn request_error(error: &anyhow::Error) -> Self {
        match error
            .downcast_ref::<lsp::ResponseError>()
            .map(|error| error.code)
        {
            Some(lsp::ResponseErrorCode::ContentModified) => Self::Stale,
            Some(lsp::ResponseErrorCode::MethodNotFound) => Self::Unavailable,
            Some(
                lsp::ResponseErrorCode::ServerCancelled
                | lsp::ResponseErrorCode::Other(lsp::error_codes::REQUEST_CANCELLED),
            ) => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

struct CallHierarchyPreview;

fn toggle_call_hierarchy(
    editor: Entity<Editor>,
    mode: CallHierarchyMode,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = editor.read(cx).workspace() else {
        log::error!("call hierarchy: editor has no workspace");
        return;
    };

    let project = workspace.read(cx).project().clone();
    let workspace_weak = workspace.downgrade();

    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            CallHierarchyView::new(editor, project, workspace_weak, mode, window, cx)
        });
    });
}

fn item_location(item: &CallHierarchyItem) -> Location {
    Location {
        buffer: item.buffer.clone(),
        range: item.selection_range.clone(),
    }
}

async fn attach_labels(calls: &mut [Call], project: &Entity<Project>, cx: &mut AsyncWindowContext) {
    let mut fallback_groups = Vec::<(Arc<Language>, Vec<usize>)>::new();
    for (index, call) in calls.iter_mut().enumerate() {
        let Some(language) = call
            .item
            .buffer
            .read_with(cx, |buffer, _| buffer.language().cloned())
        else {
            continue;
        };
        if let Some(label) = signature_label(&call.item, &language) {
            call.label = Some(Arc::new(label));
            call.label_includes_detail = true;
            continue;
        }
        match fallback_groups
            .iter_mut()
            .find(|(group_language, _)| group_language.name() == language.name())
        {
            Some((_, indices)) => indices.push(index),
            None => fallback_groups.push((language, vec![index])),
        }
    }
    if fallback_groups.is_empty() {
        return;
    }
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    for (language, indices) in fallback_groups {
        let Some(lsp_adapter) = language_registry
            .lsp_adapters(&language.name())
            .first()
            .cloned()
        else {
            continue;
        };
        let symbols = indices
            .iter()
            .map(|&index| language::Symbol {
                name: calls[index].item.name.clone(),
                kind: lsp_to_symbol_kind(calls[index].item.kind),
                container_name: None,
            })
            .collect::<Vec<_>>();
        let Some(labels) = lsp_adapter
            .labels_for_symbols(&symbols, &language)
            .await
            .log_err()
        else {
            continue;
        };
        for (index, label) in indices.into_iter().zip(labels) {
            calls[index].label_includes_detail = label
                .as_ref()
                .is_some_and(|label| detail_from_label_suffix(label).is_some());
            calls[index].label = label.map(Arc::new);
        }
    }
}

fn measure_labels(calls: &mut [Call], modal_width: Pixels, window: &Window, cx: &App) {
    let row_insets = (DynamicSpacing::Base04.rems(cx).to_pixels(window.rem_size())
        + DynamicSpacing::Base06.rems(cx).to_pixels(window.rem_size()))
        * 2.;
    let available_width = modal_width - row_insets;
    let settings = ThemeSettings::get_global(cx);
    let buffer_font_size = settings.buffer_font_size(cx);
    let path_font_size = TextSize::Small.rems(cx).to_pixels(window.rem_size());
    for call in calls.iter_mut() {
        let name_text = call
            .display
            .label_text
            .as_ref()
            .unwrap_or(&call.display.name);
        let detail_text = if call.label_includes_detail {
            None
        } else {
            call.display.detail.as_ref()
        };

        let gap = rems(0.25).to_pixels(window.rem_size());
        let name_width = shaped_width(
            name_text.clone(),
            settings.buffer_font.clone(),
            buffer_font_size,
            window,
        )
        .ceil();
        let detail_width = match detail_text {
            Some(detail) => {
                shaped_width(
                    detail.clone(),
                    settings.buffer_font.clone(),
                    buffer_font_size,
                    window,
                )
                .ceil()
                    + gap
            }
            None => px(0.),
        };
        let signature_width = name_width + detail_width;

        let path_width = call
            .display
            .path
            .clone()
            .map(|path| shaped_width(path, settings.ui_font.clone(), path_font_size, window))
            .unwrap_or_default();
        call.display.needs_tooltip = signature_width.max(path_width) > available_width;
    }
}

fn call_display_path(buffer: &Buffer, cx: &App) -> Option<PathBuf> {
    let file = buffer.file()?;
    Some(
        if let Some(project_file) = project::File::from_dyn(Some(file))
            && project_file.worktree.read(cx).is_visible()
        {
            project_file.full_path(cx)
        } else if let Some(local_file) = file.as_local() {
            local_file.abs_path(cx).compact()
        } else {
            file.full_path(cx)
        },
    )
}

fn signature_label(item: &CallHierarchyItem, language: &Arc<Language>) -> Option<CodeLabel> {
    let detail = item
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())?;
    let signature = collapse_whitespace(detail);
    let name_start = find_symbol_name(&signature, &item.name)?;
    let filter_range = name_start..name_start + item.name.len();
    let source = Rope::from_iter([signature.as_str(), " {}"]);
    let runs = language
        .highlight_text(&source, 0..signature.len())
        .collect();
    Some(CodeLabel::new(signature, filter_range, runs))
}

fn collapse_whitespace(text: &str) -> String {
    fn is_word(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }

    let mut result = String::new();
    let mut previous_indent = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.chars().take_while(|ch| ch.is_whitespace()).count();
        let fragment = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        if result.is_empty() {
            result = fragment;
        } else {
            let opens_block = indent > previous_indent
                && result.chars().last().is_some_and(|last| !is_word(last));
            let closes_block = indent < previous_indent
                && fragment.chars().next().is_some_and(|first| !is_word(first));
            if closes_block && result.ends_with(',') {
                result.pop();
            }
            if !opens_block && !closes_block {
                result.push(' ');
            }
            result.push_str(&fragment);
        }
        previous_indent = indent;
    }
    if result.ends_with(',') {
        result.pop();
    }
    result
}

fn find_symbol_name(text: &str, symbol_name: &str) -> Option<usize> {
    if symbol_name.is_empty() {
        return None;
    }
    text.match_indices(symbol_name)
        .map(|(start, _)| start)
        .find(|&start| {
            let boundary_before = text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
            let boundary_after = text[start + symbol_name.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
            boundary_before && boundary_after
        })
}

fn identity_matches(count: usize) -> Vec<StringMatch> {
    (0..count)
        .map(|index| StringMatch {
            candidate_id: index,
            score: 0.0,
            positions: Vec::new(),
            string: String::new(),
        })
        .collect()
}

/// Extracts display information from a `Call` for rendering in UI.
fn compute_call_display(call: &Call, cx: &App) -> CallDisplay {
    let buffer = call.target.buffer.read(cx);
    let line_number = call.target.range.start.to_point(&buffer.snapshot()).row + 1;
    let path = call_display_path(buffer, cx).map(|path| {
        let path = path.to_string_lossy();
        SharedString::from(if call.site_count > 1 {
            format!(
                "{path}:{line_number} ({})",
                ui::t("{} calls").replace("{}", &call.site_count.to_string())
            )
        } else {
            format!("{path}:{line_number}")
        })
    });

    let detail = extract_call_detail(call).map(SharedString::from);
    let full_signature = SharedString::from(match &detail {
        Some(detail) => format!("{} {detail}", call.item.name),
        None => call.item.name.clone(),
    });
    let label_text = call
        .label
        .as_ref()
        .map(|label| SharedString::from(label.text.clone()));
    let separate_detail = if label_text.is_some() && !call.label_includes_detail {
        detail.clone()
    } else {
        None
    };

    CallDisplay {
        name: SharedString::from(call.item.name.clone()),
        detail,
        path,
        full_signature,
        label_text,
        separate_detail,
        needs_tooltip: false,
    }
}

fn extract_call_detail(call: &Call) -> Option<String> {
    let detail = if let Some(detail) = call.label.as_deref().and_then(detail_from_label_suffix) {
        Some(detail)
    } else {
        call.item
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
            .and_then(|detail| {
                trim_detail_after_symbol_name(detail, &call.item.name)
                    .or_else(|| Some(detail.to_owned()))
            })
    };
    detail.map(|detail| collapse_whitespace(&detail))
}

fn detail_from_label_suffix(label: &CodeLabel) -> Option<String> {
    label
        .text
        .get(label.filter_range.end..)
        .map(str::trim)
        .filter(|suffix| !suffix.is_empty())
        .map(ToOwned::to_owned)
}

fn trim_detail_after_symbol_name(detail: &str, symbol_name: &str) -> Option<String> {
    let name_start = find_symbol_name(detail, symbol_name)?;
    let suffix = detail.get(name_start + symbol_name.len()..)?.trim();
    (!suffix.is_empty()).then(|| suffix.to_owned())
}

fn shaped_width(
    text: SharedString,
    font: gpui::Font,
    font_size: Pixels,
    window: &Window,
) -> Pixels {
    let run = TextRun {
        len: text.len(),
        font,
        color: gpui::Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text, font_size, &[run], None)
        .width
}

fn render_item(
    call_item: &Call,
    match_ranges: impl IntoIterator<Item = Range<usize>>,
    cx: &App,
) -> (StyledText, Option<StyledText>) {
    let mut base_text_style = buffer_text_style(cx);
    base_text_style.text_overflow = Some(gpui::TextOverflow::Truncate(SharedString::from("…")));

    let highlight_style = HighlightStyle {
        background_color: Some(cx.theme().colors().text_accent.alpha(0.3)),
        ..HighlightStyle::default()
    };

    let detail_styled = if call_item.label_includes_detail {
        None
    } else {
        call_item.display.detail.clone().map(|detail| {
            let mut detail_style = base_text_style.clone();
            detail_style.color = cx.theme().colors().text_muted;
            StyledText::new(detail).with_default_highlights(&detail_style, std::iter::empty())
        })
    };

    let name_styled = if let Some((label, label_text)) = call_item
        .label
        .as_ref()
        .zip(call_item.display.label_text.clone())
    {
        let syntax_runs = cx.theme().syntax().resolve_runs(&label.runs);
        let custom_highlights = match_ranges.into_iter().map(|range| {
            let start = label.filter_range.start + range.start;
            let end = label.filter_range.start + range.end;
            (start..end, highlight_style)
        });

        StyledText::new(label_text).with_default_highlights(
            &base_text_style,
            gpui::combine_highlights(custom_highlights, syntax_runs),
        )
    } else {
        StyledText::new(call_item.display.name.clone()).with_default_highlights(
            &base_text_style,
            match_ranges.into_iter().map(|r| (r, highlight_style)),
        )
    };

    (name_styled, detail_styled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gpui::{Hsla, TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, LanguageConfig, LanguageMatcher, LanguageName};
    use project::{CallHierarchyItem, FakeFs};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use theme::SyntaxTheme;
    use util::{path, rel_path::rel_path};
    use workspace::{AppState, MultiWorkspace};

    #[gpui::test]
    async fn test_call_display_basic(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"src": {"main.rs": source()}}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "my_function",
            path!("/test/src/main.rs").as_ref(),
            10,
            None,
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        #[cfg(not(windows))]
        let expected_path = "test/src/main.rs:11";
        #[cfg(windows)]
        let expected_path = "test\\src\\main.rs:11";

        assert_eq!(display.name, "my_function");
        assert_eq!(display.detail, None);
        assert_eq!(display.path.as_deref(), Some(expected_path));
    }

    #[gpui::test]
    async fn test_call_display_external_path_compacted(cx: &mut TestAppContext) {
        init_test(cx);

        let home_dir = util::paths::home_dir();
        let external_path = home_dir
            .join("projects")
            .join("app")
            .join("src")
            .join("main.rs");

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        fs.insert_tree(
            &home_dir,
            json!({"projects": {"app": {"src": {"main.rs": source()}}}}),
        )
        .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call("my_function", &external_path, 10, None, &project, cx).await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
        let expected_path = "~/projects/app/src/main.rs:11".to_string();
        #[cfg(windows)]
        let expected_path = format!("{}:11", external_path.to_string_lossy());

        assert_eq!(display.name, "my_function");
        assert_eq!(display.detail, None);
        assert_eq!(display.path.as_deref(), Some(expected_path.as_str()));
    }

    #[gpui::test]
    async fn test_call_display_with_detail(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"src": {"lib.rs": source()}}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "helper",
            path!("/test/src/lib.rs").as_ref(),
            5,
            Some("fn helper() -> i32".to_string()),
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        #[cfg(not(windows))]
        let expected_path = "test/src/lib.rs:6";
        #[cfg(windows)]
        let expected_path = "test\\src\\lib.rs:6";

        assert_eq!(display.name, "helper");
        assert_eq!(display.detail.as_deref(), Some("() -> i32"));
        assert_eq!(display.path.as_deref(), Some(expected_path));
    }

    #[gpui::test]
    async fn test_call_display_prefers_label_suffix(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"src": {"lib.rs": source()}}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let mut call = make_call(
            "helper",
            path!("/test/src/lib.rs").as_ref(),
            5,
            Some("fn helper(&self) -> i32".to_string()),
            &project,
            cx,
        )
        .await;
        call.label = Some(Arc::new(CodeLabel::new(
            "fn helper(&self) -> i32".to_string(),
            3..9,
            Vec::new(),
        )));

        let display = cx.update(|cx| compute_call_display(&call, cx));
        assert_eq!(display.detail.as_deref(), Some("(&self) -> i32"));
    }

    #[gpui::test]
    async fn test_call_display_trims_raw_detail_after_symbol_name(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"src": {"lib.rs": source()}}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "helper",
            path!("/test/src/lib.rs").as_ref(),
            5,
            Some("fn helper(&self, arg: i32) -> i32".to_string()),
            &project,
            cx,
        )
        .await;

        let display = cx.update(|cx| compute_call_display(&call, cx));
        assert_eq!(display.detail.as_deref(), Some("(&self, arg: i32) -> i32"));
    }

    #[gpui::test]
    async fn test_call_display_multiline_detail(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "foo",
            path!("/test/main.rs").as_ref(),
            0,
            Some("line1\nline2\nline3".to_string()),
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        assert_eq!(display.name, "foo");
        assert_eq!(display.detail.as_deref(), Some("line1 line2 line3"));
    }

    #[gpui::test]
    async fn test_call_display_multiline_where_clause(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "contains",
            path!("/test/main.rs").as_ref(),
            0,
            Some(
                "fn contains<Q>(&self, value: &Q) -> bool\nwhere\n    Q: ?Sized,\n    T: Borrow<Q>,"
                    .to_string(),
            ),
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        assert_eq!(
            display.detail.as_deref(),
            Some("<Q>(&self, value: &Q) -> bool where Q: ?Sized, T: Borrow<Q>")
        );
    }

    #[gpui::test]
    async fn test_call_display_multiline_params(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "hints",
            path!("/test/main.rs").as_ref(),
            0,
            Some(
                "fn hints(\n    hints: &mut Vec<InlayHint>,\n    ctx: &mut InlayHintCtx,\n)"
                    .to_string(),
            ),
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        assert_eq!(
            display.detail.as_deref(),
            Some("(hints: &mut Vec<InlayHint>, ctx: &mut InlayHintCtx)")
        );
    }

    #[gpui::test]
    async fn test_call_display_single_letter_name(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "f",
            path!("/test/main.rs").as_ref(),
            0,
            Some("fn f()".to_string()),
            &project,
            cx,
        )
        .await;
        let display = cx.update(|cx| compute_call_display(&call, cx));

        assert_eq!(display.detail.as_deref(), Some("()"));
    }

    #[gpui::test]
    async fn test_signature_label_highlights(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;

        let call = make_call(
            "handle_event",
            path!("/test/main.rs").as_ref(),
            0,
            Some("fn handle_event(\n    ctx: &mut InlayHintCtx<'_>,\n) -> bool".to_string()),
            &project,
            cx,
        )
        .await;

        let language = rust_lang_with_highlights();
        let label = signature_label(&call.item, &language).expect("signature label");
        assert_eq!(
            label.text,
            "fn handle_event(ctx: &mut InlayHintCtx<'_>) -> bool"
        );
        assert_eq!(label.filter_range, 3..15);
        assert_eq!(&label.text[label.filter_range.clone()], "handle_event");

        let grammar = language.grammar().expect("grammar");
        let keyword = grammar.highlight_id_for_name("keyword").expect("keyword");
        let function = grammar.highlight_id_for_name("function").expect("function");
        let type_id = grammar.highlight_id_for_name("type").expect("type");
        let lifetime = grammar.highlight_id_for_name("lifetime").expect("lifetime");
        assert_eq!(
            label.runs,
            vec![
                (0..2, keyword),
                (3..15, function),
                (22..25, keyword),
                (26..38, type_id),
                (39..41, lifetime),
            ]
        );
    }

    #[gpui::test]
    async fn test_tooltip_appends_detail_only_when_label_lacks_it(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"src": {"main.rs": source()}}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let _fake_servers = project.read_with(cx, |project, _| {
            project.languages().add(rust_lang());
            project.languages().register_fake_lsp(
                "Rust",
                FakeLspAdapter {
                    label_for_symbol: Some(Box::new(|symbol, _| {
                        let (text, filter_range) = match symbol.name.as_str() {
                            "helper" => ("func helper", 5..11),
                            "Foo" => ("type Foo struct {}", 5..8),
                            _ => return None,
                        };
                        Some(CodeLabel::new(text.to_string(), filter_range, Vec::new()))
                    })),
                    ..FakeLspAdapter::default()
                },
            )
        });
        let mut window_cx = cx
            .add_empty_window()
            .update(|window, cx| window.to_async(cx));

        let cases = [
            (
                "helper",
                "github.com/foo/bar",
                "func helper",
                Some("github.com/foo/bar"),
            ),
            ("Foo", "pkg/path", "type Foo struct {}", None),
            (
                "helper",
                "fn helper(&self) -> i32",
                "fn helper(&self) -> i32",
                None,
            ),
            ("Widget", "ns::Widget", "ns::Widget", None),
        ];
        let mut calls = Vec::new();
        for (name, detail, _, _) in cases {
            calls.push(
                make_call(
                    name,
                    path!("/test/src/main.rs").as_ref(),
                    5,
                    Some(detail.to_string()),
                    &project,
                    cx,
                )
                .await,
            );
        }

        attach_labels(&mut calls, &project, &mut window_cx).await;

        for (call, (name, detail, expected_label, expected_detail)) in calls.iter().zip(cases) {
            let display = cx.update(|cx| compute_call_display(call, cx));
            assert_eq!(
                display.label_text.as_deref(),
                Some(expected_label),
                "case: name={name}, detail={detail}"
            );
            assert_eq!(
                display.separate_detail.as_deref(),
                expected_detail,
                "case: name={name}, detail={detail}"
            );
        }
    }

    #[test]
    fn test_find_symbol_name() {
        assert_eq!(find_symbol_name("fn f()", "f"), Some(3));
        assert_eq!(find_symbol_name("static void a(int a)", "a"), Some(12));
        assert_eq!(
            find_symbol_name("fn contains<Q>(q: &Q)", "contains"),
            Some(3)
        );
        assert_eq!(find_symbol_name("fn foo_bar(foo: Foo)", "foo"), Some(11));
        assert_eq!(find_symbol_name("namespace::Class", "foo"), None);
        assert_eq!(find_symbol_name("fn foo()", ""), None);
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_basic(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("main", uri, 0)])) }
            }
        });

        fake_server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            move |_, _| {
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                        to: make_lsp_call_hierarchy_item("helper", uri, 1),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("Call hierarchy modal should be open");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.state, FetchState::Loaded);
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("main")
            );
            assert_eq!(delegate.calls.len(), 1);
            assert_eq!(delegate.calls[0].item.name, "helper");
            assert_eq!(delegate.calls[0].site_count, 1);
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_incoming_mode(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)])) }
            }
        });

        fake_server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            move |_, _| {
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                        from_ranges: vec![lsp::Range {
                            start: lsp::Position {
                                line: 0,
                                character: 12,
                            },
                            end: lsp::Position {
                                line: 0,
                                character: 18,
                            },
                        }],
                    }]))
                }
            }
        });

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("Call hierarchy modal should be open in incoming mode");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Incoming);
            assert_eq!(delegate.calls.len(), 1);
            assert_eq!(delegate.calls[0].item.name, "main");
            let target_start = delegate.calls[0]
                .target
                .range
                .start
                .to_point(&delegate.calls[0].target.buffer.read(cx).snapshot());
            assert_eq!(target_start, language::Point::new(0, 12));
        });

        let editor = workspace
            .update(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            .expect("editor should be open");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        cx.dispatch_action(menu::SelectNext);
        let highlighted_rows = highlighted_display_rows(&editor, cx);
        assert_eq!(
            highlighted_rows,
            vec![0],
            "selecting a call should preview its call site in the editor"
        );

        cx.dispatch_action(menu::Cancel);
        let highlighted_rows = highlighted_display_rows(&editor, cx);
        assert_eq!(
            highlighted_rows,
            Vec::<u32>::new(),
            "dismissing the modal should clear the preview highlights"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_filtering(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) = setup_modal_test(
            "fn main() { foo(); bar(); baz(); }\nfn foo() {}\nfn bar() {}\nfn baz() {}\n",
            cx,
        )
        .await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("main", uri, 0)])) }
            }
        });

        fake_server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move {
                    Ok(Some(vec![
                        lsp::CallHierarchyOutgoingCall {
                            to: make_lsp_call_hierarchy_item("foo", uri.clone(), 1),
                            from_ranges: Vec::new(),
                        },
                        lsp::CallHierarchyOutgoingCall {
                            to: make_lsp_call_hierarchy_item("bar_1", uri.clone(), 2),
                            from_ranges: Vec::new(),
                        },
                        lsp::CallHierarchyOutgoingCall {
                            to: make_lsp_call_hierarchy_item("bar_2", uri.clone(), 2),
                            from_ranges: Vec::new(),
                        },
                        lsp::CallHierarchyOutgoingCall {
                            to: make_lsp_call_hierarchy_item("baz", uri, 3),
                            from_ranges: Vec::new(),
                        },
                    ]))
                }
            }
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();

        let modal = workspace.update(cx, |workspace, cx| {
            workspace.active_modal::<CallHierarchyView>(cx)
        });
        assert!(modal.is_some(), "Modal should be open");

        let modal = modal.unwrap();
        let match_count_before =
            modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.matches.len());
        assert_eq!(match_count_before, 4, "Should have 4 matches initially");

        let task = modal.update_in(cx, |view, window, cx| {
            view.picker.update(cx, |picker, cx| {
                picker
                    .delegate
                    .update_matches("bar".to_string(), window, cx)
            })
        });
        task.await;
        cx.executor().run_until_parked();

        let match_count_after =
            modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.matches.len());
        assert_eq!(
            match_count_after, 2,
            "Filter 'bar' should match 2 entries (bar, baz)"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_direction_toggle(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)])) }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                        to: make_lsp_call_hierarchy_item("callee", uri, 1),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            move |_, _| {
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("caller", uri, 0),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Outgoing);
            assert_eq!(delegate.calls[0].item.name, "callee");
        });

        let picker_focused = cx.update(|window, cx| {
            modal
                .read(cx)
                .picker
                .focus_handle(cx)
                .contains_focused(window, cx)
        });
        assert!(picker_focused, "opening the modal should focus the picker");

        cx.dispatch_action(ToggleDirection);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Incoming);
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("helper"),
                "toggling direction should keep the same root"
            );
            assert_eq!(delegate.calls[0].item.name, "caller");
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Outgoing);
            assert_eq!(delegate.calls[0].item.name, "callee");
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        let has_modal = workspace.update(cx, |workspace, cx| {
            workspace.active_modal::<CallHierarchyView>(cx).is_some()
        });
        assert!(
            !has_modal,
            "dispatching the current mode's action should dismiss the modal"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_expand_and_back(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) = setup_modal_test(
            "fn main() { alpha(); helper(); zeta(); }\nfn alpha() {}\nfn helper() { leaf(); }\nfn zeta() {}\nfn leaf() {}\n",
            cx,
        )
        .await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("main", uri, 0)])) }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            move |params, _| {
                let uri = test_uri.clone();
                async move {
                    let callees = match params.item.name.as_str() {
                        "main" => vec![
                            make_lsp_call_hierarchy_item("alpha", uri.clone(), 1),
                            make_lsp_call_hierarchy_item("helper", uri.clone(), 2),
                            make_lsp_call_hierarchy_item("zeta", uri, 3),
                        ],
                        "helper" => vec![make_lsp_call_hierarchy_item("leaf", uri, 4)],
                        _ => Vec::new(),
                    };
                    Ok(Some(
                        callees
                            .into_iter()
                            .map(|to| lsp::CallHierarchyOutgoingCall {
                                to,
                                from_ranges: Vec::new(),
                            })
                            .collect(),
                    ))
                }
            }
        });

        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        let picker = modal.read_with(cx, |view, _| view.picker.clone());
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .calls
                    .iter()
                    .map(|call| call.item.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["alpha", "helper", "zeta"]
            );
        });

        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("right", editor::actions::MoveRight, Some("Editor")),
                gpui::KeyBinding::new("left", editor::actions::MoveLeft, Some("Editor")),
                gpui::KeyBinding::new("down", menu::SelectNext, Some("Picker > Editor")),
                gpui::KeyBinding::new(
                    "cmd-k right",
                    menu::SelectChild,
                    Some("CallHierarchyPicker > Picker > Editor"),
                ),
                gpui::KeyBinding::new(
                    "cmd-k left",
                    menu::SelectParent,
                    Some("CallHierarchyPicker > Picker > Editor"),
                ),
            ]);
        });

        cx.simulate_keystrokes("down cmd-k right");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("helper"),
                "the expand chord should re-root the hierarchy at the selected call"
            );
            assert_eq!(
                delegate
                    .root_stack
                    .iter()
                    .filter_map(|parent| parent.root.as_ref().map(|item| item.name.as_str()))
                    .collect::<Vec<_>>(),
                vec!["main"]
            );
            assert_eq!(delegate.calls[0].item.name, "leaf");
            assert_eq!(view.picker.read(cx).query(cx), "");
        });

        cx.simulate_keystrokes("cmd-k right");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("leaf")
            );
            assert_eq!(delegate.state, FetchState::Loaded);
            assert_eq!(
                delegate.calls.len(),
                0,
                "leaf function should have no callees"
            );
        });

        cx.simulate_keystrokes("cmd-k left");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("helper"),
                "the back chord should step back up from the empty leaf state"
            );
            assert_eq!(delegate.selected_index, 0);
            assert_eq!(
                delegate.selected_call().map(|call| call.item.name.as_str()),
                Some("leaf"),
                "stepping back should select the item we drilled into"
            );
        });

        cx.simulate_keystrokes("cmd-k left");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("main")
            );
            assert_eq!(delegate.root_stack.len(), 0);
            assert_eq!(
                delegate.selected_index, 1,
                "stepping back should reselect the item we drilled into, not the first row"
            );
            assert_eq!(
                delegate.selected_call().map(|call| call.item.name.as_str()),
                Some("helper")
            );
        });

        let collapsed_again = picker.update_in(cx, |picker, window, cx| {
            picker.delegate.select_parent(window, cx)
        });
        assert_eq!(collapsed_again, None);

        cx.simulate_input("he");
        cx.simulate_keystrokes("right");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("main"),
                "a bare arrow must not expand the hierarchy"
            );
            assert_eq!(view.picker.read(cx).query(cx), "he");
        });

        cx.simulate_keystrokes("cmd-k right");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate
                    .root_item
                    .as_ref()
                    .map(|root_item| root_item.name.as_str()),
                Some("helper"),
                "expanding a filtered selection should drill into it"
            );
            assert_eq!(view.picker.read(cx).query(cx), "");
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_refreshes_on_buffer_registration(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        let server_ready = Arc::new(AtomicBool::new(false));
        let prepare_requests = Arc::new(AtomicUsize::new(0));
        let (unblock_first_prepare, first_prepare_blocked) =
            futures::channel::oneshot::channel::<()>();
        let mut first_prepare_blocked = Some(first_prepare_blocked);
        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            let server_ready = server_ready.clone();
            let prepare_requests = prepare_requests.clone();
            move |_, _| {
                prepare_requests.fetch_add(1, Ordering::AcqRel);
                let blocked = first_prepare_blocked.take();
                let uri = uri.clone();
                let server_ready = server_ready.clone();
                async move {
                    if let Some(blocked) = blocked {
                        blocked.await.ok();
                    }
                    if server_ready.load(Ordering::Acquire) {
                        Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)]))
                    } else {
                        Ok(Some(Vec::new()))
                    }
                }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            move |_, _| {
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        let (project, buffer_id) = modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.state, FetchState::Loading);
            let buffer = delegate
                .queried_buffer
                .clone()
                .expect("queried buffer should be recorded");
            (delegate.project.clone(), buffer.read(cx).remote_id())
        });
        let emit_registered = |cx: &mut VisualTestContext| {
            project.update(cx, |_, cx| {
                cx.emit(project::Event::LanguageServerBufferRegistered {
                    server_id: lsp::LanguageServerId(0),
                    buffer_id,
                    buffer_abs_path: std::path::PathBuf::from(path!("/test/src/main.rs")),
                    name: None,
                });
            });
        };
        let fetch_state = |cx: &mut VisualTestContext| {
            modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state)
        };

        emit_registered(cx);
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(cx), prepare_requests.load(Ordering::Acquire)),
            (FetchState::Loading, 1),
            "registration should not replace the pending preparation"
        );

        unblock_first_prepare.send(()).unwrap();
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(cx), prepare_requests.load(Ordering::Acquire)),
            (FetchState::NoSymbol, 2),
            "registration during an empty preparation should retry once it finishes"
        );

        server_ready.store(true, Ordering::Release);
        emit_registered(cx);
        cx.executor().run_until_parked();
        assert_eq!(prepare_requests.load(Ordering::Acquire), 3);
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.root_item.as_ref().map(|item| item.name.as_str()),
                Some("helper"),
                "registration after an empty result should retry the preparation"
            );
            assert_eq!(delegate.calls[0].item.name, "main");
        });

        emit_registered(cx);
        cx.executor().run_until_parked();
        assert_eq!(
            prepare_requests.load(Ordering::Acquire),
            3,
            "registration after results arrived should not refetch"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_recovers_when_invoked_before_server_registration(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let server_ready = Arc::new(AtomicBool::new(false));
        let prepare_requests = Arc::new(AtomicUsize::new(0));
        let test_uri = lsp::Uri::from_file_path(path!("/test/src/main.rs")).unwrap();
        let (workspace, mut fake_servers, cx) = open_modal_test_editor(
            "fn main() { helper(); }\nfn helper() {}\n",
            vec![call_hierarchy_adapter(Some(Box::new({
                let server_ready = server_ready.clone();
                let prepare_requests = prepare_requests.clone();
                move |fake_server| {
                    fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
                        let uri = test_uri.clone();
                        let server_ready = server_ready.clone();
                        let prepare_requests = prepare_requests.clone();
                        move |_, _| {
                            prepare_requests.fetch_add(1, Ordering::AcqRel);
                            let uri = uri.clone();
                            let server_ready = server_ready.clone();
                            async move {
                                if server_ready.load(Ordering::Acquire) {
                                    Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)]))
                                } else {
                                    Ok(Some(Vec::new()))
                                }
                            }
                        }
                    });
                    fake_server
                        .set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
                            let uri = test_uri.clone();
                            move |_, _| {
                                let uri = uri.clone();
                                async move {
                                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                                        from_ranges: Vec::new(),
                                    }]))
                                }
                            }
                        });
                }
            })))],
            cx,
        )
        .await;

        let registered_servers = workspace.update(cx, |workspace, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("editor should be open");
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("editor should have a singleton buffer");
            workspace
                .project()
                .read(cx)
                .lsp_store()
                .read(cx)
                .relevant_server_ids_for_capability_check(&buffer, cx)
                .len()
        });
        assert_eq!(
            registered_servers, 0,
            "the hierarchy should be invoked before the server has the buffer"
        );

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        assert_eq!(
            (
                modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state),
                prepare_requests.load(Ordering::Acquire)
            ),
            (FetchState::NoSymbol, 1),
            "server registration should ask the server that just got the buffer"
        );

        let fake_server = fake_servers[0]
            .next()
            .await
            .expect("server should have started");
        fake_server.start_progress("indexing").await;
        cx.executor().run_until_parked();
        server_ready.store(true, Ordering::Release);
        fake_server.end_progress("indexing");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.root_item.as_ref().map(|item| item.name.as_str()),
                Some("helper"),
                "a server that registered the buffer should be asked again once its work ends"
            );
            assert_eq!(delegate.calls[0].item.name, "main");
        });
        assert_eq!(prepare_requests.load(Ordering::Acquire), 2);
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_limits_retries_after_server_work(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, _test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        let prepare_requests = Arc::new(AtomicUsize::new(0));
        let (unblock_first_prepare, first_prepare_blocked) =
            futures::channel::oneshot::channel::<()>();
        let (unblock_fourth_prepare, fourth_prepare_blocked) =
            futures::channel::oneshot::channel::<()>();
        let mut blocked_prepares = [
            Some(first_prepare_blocked),
            None,
            None,
            Some(fourth_prepare_blocked),
        ];
        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let prepare_requests = prepare_requests.clone();
            move |_, _| {
                let request_index = prepare_requests.fetch_add(1, Ordering::AcqRel);
                let blocked = blocked_prepares
                    .get_mut(request_index)
                    .and_then(Option::take);
                async move {
                    if let Some(blocked) = blocked {
                        blocked.await.ok();
                    }
                    Ok(Some(Vec::new()))
                }
            }
        });
        let open_modal = |cx: &mut VisualTestContext| {
            cx.dispatch_action(ShowIncomingCalls);
            cx.executor().run_until_parked();
            workspace
                .update(cx, |workspace, cx| {
                    workspace.active_modal::<CallHierarchyView>(cx)
                })
                .expect("modal should be open")
        };
        let fetch_state = |modal: &Entity<CallHierarchyView>, cx: &mut VisualTestContext| {
            modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state)
        };
        let prepare_count = || prepare_requests.load(Ordering::Acquire);

        fake_server.start_progress("indexing").await;
        cx.executor().run_until_parked();
        let modal = open_modal(cx);
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::Loading, 1)
        );
        fake_server.end_progress("indexing");
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::Loading, 1),
            "a server finishing work should not replace the pending preparation"
        );
        unblock_first_prepare.send(()).unwrap();
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 2),
            "a server that finished work during the preparation should be asked again after an empty result"
        );
        fake_server.start_progress("after-retry").await;
        fake_server.end_progress("after-retry");
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 3),
            "work started after invoking should still retry once when work running at invocation already did"
        );
        fake_server.start_progress("after-second-retry").await;
        fake_server.end_progress("after-second-retry");
        cx.executor().run_until_parked();
        assert_eq!(
            prepare_count(),
            3,
            "work started after invoking should retry at most once"
        );

        cx.dispatch_action(menu::Cancel);
        drop(modal);
        fake_server.start_progress("indexing-again").await;
        cx.executor().run_until_parked();
        let modal = open_modal(cx);
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::Loading, 4)
        );
        fake_server.end_progress("indexing-again");
        fake_server.start_progress("background").await;
        cx.executor().run_until_parked();
        unblock_fourth_prepare.send(()).unwrap();
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 4),
            "a server that is busy again when the result arrives should be waited for"
        );
        fake_server.end_progress("background");
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 5),
            "a server that was busy when the hierarchy was invoked should be asked again once idle"
        );

        cx.dispatch_action(menu::Cancel);
        drop(modal);
        fake_server.start_progress("rebuilding").await;
        cx.executor().run_until_parked();
        let modal = open_modal(cx);
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 6)
        );
        fake_server.start_progress("short-task").await;
        fake_server.end_progress("short-task");
        cx.executor().run_until_parked();
        assert_eq!(
            prepare_count(),
            6,
            "a server that is still busy should not be asked again"
        );
        fake_server.end_progress("rebuilding");
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 7),
            "a server should be asked again once all its work ends"
        );

        cx.dispatch_action(menu::Cancel);
        drop(modal);
        let modal = open_modal(cx);
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 8)
        );
        fake_server.start_progress("own-request").await;
        fake_server.end_progress("own-request");
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 9)
        );
        let lsp_store =
            workspace.read_with(cx, |workspace, cx| workspace.project().read(cx).lsp_store());
        let emit_work_end = |server_id: lsp::LanguageServerId,
                             token: &str,
                             cx: &mut VisualTestContext| {
            lsp_store.update(cx, |_, cx| {
                cx.emit(LspStoreEvent::LanguageServerUpdate {
                    language_server_id: server_id,
                    name: None,
                    message: proto::update_language_server::Variant::WorkEnd(proto::LspWorkEnd {
                        token: Some(proto::ProgressToken {
                            value: Some(proto::progress_token::Value::String(token.to_string())),
                        }),
                    }),
                });
            });
        };
        emit_work_end(
            lsp::LanguageServerId(usize::MAX),
            "indexing-before-join",
            cx,
        );
        cx.executor().run_until_parked();
        assert_eq!(
            prepare_count(),
            9,
            "work of a server without the buffer should not retry"
        );
        emit_work_end(fake_server.server.server_id(), "indexing-before-join", cx);
        cx.executor().run_until_parked();
        assert_eq!(
            (fetch_state(&modal, cx), prepare_count()),
            (FetchState::NoSymbol, 10),
            "work this client never saw starting should retry even after the shared retry was used"
        );
        emit_work_end(fake_server.server.server_id(), "loading-before-join", cx);
        cx.executor().run_until_parked();
        assert_eq!(
            prepare_count(),
            10,
            "work this client never saw starting should retry at most once"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_progress_of_each_request_does_not_loop(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, fake_server, _test_uri, cx) = setup_modal_test("fn main() {}\n", cx).await;

        let prepare_requests = Arc::new(AtomicUsize::new(0));
        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let prepare_requests = prepare_requests.clone();
            let progress_server = fake_server.clone();
            move |_, _| {
                let request_index = prepare_requests.fetch_add(1, Ordering::AcqRel);
                let progress_server = progress_server.clone();
                async move {
                    if request_index < 10 {
                        let token = format!("prepare-{request_index}");
                        progress_server.start_progress(token.clone()).await;
                        progress_server.end_progress(token);
                    }
                    Ok(Some(Vec::new()))
                }
            }
        });

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        assert_eq!(
            (
                modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state),
                prepare_requests.load(Ordering::Acquire)
            ),
            (FetchState::NoSymbol, 2),
            "progress reported for each request should cause at most one retry"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_retry_is_not_blocked_by_other_busy_servers(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, mut fake_servers, cx) = open_modal_test_editor(
            "fn main() { helper(); }\nfn helper() {}\n",
            vec![
                call_hierarchy_adapter(None),
                FakeLspAdapter {
                    name: "no-call-hierarchy",
                    ..FakeLspAdapter::default()
                },
            ],
            cx,
        )
        .await;
        let call_hierarchy_server = fake_servers[0].next().await.unwrap();
        let other_server = fake_servers[1].next().await.unwrap();
        cx.executor().run_until_parked();
        let test_uri = lsp::Uri::from_file_path(path!("/test/src/main.rs")).unwrap();

        let server_ready = Arc::new(AtomicBool::new(false));
        let prepare_requests = Arc::new(AtomicUsize::new(0));
        call_hierarchy_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            let server_ready = server_ready.clone();
            let prepare_requests = prepare_requests.clone();
            move |_, _| {
                prepare_requests.fetch_add(1, Ordering::AcqRel);
                let uri = uri.clone();
                let server_ready = server_ready.clone();
                async move {
                    if server_ready.load(Ordering::Acquire) {
                        Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)]))
                    } else {
                        Ok(Some(Vec::new()))
                    }
                }
            }
        });
        call_hierarchy_server
            .set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(move |_, _| {
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                        from_ranges: Vec::new(),
                    }]))
                }
            });

        call_hierarchy_server.start_progress("indexing").await;
        other_server.start_progress("other-indexing").await;
        cx.executor().run_until_parked();
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        let fetch_state = |cx: &mut VisualTestContext| {
            modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state)
        };
        assert_eq!(
            (fetch_state(cx), prepare_requests.load(Ordering::Acquire)),
            (FetchState::NoSymbol, 1)
        );

        server_ready.store(true, Ordering::Release);
        call_hierarchy_server.end_progress("indexing");
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.root_item.as_ref().map(|item| item.name.as_str()),
                Some("helper"),
                "a busy server that is not queried should not block the retry"
            );
            assert_eq!(delegate.calls[0].item.name, "main");
        });
        assert_eq!(prepare_requests.load(Ordering::Acquire), 2);
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_keeps_pending_prepare_until_dismissed(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;

        let prepare_requests = Arc::new(AtomicUsize::new(0));
        let incoming_requests = Arc::new(AtomicUsize::new(0));
        let outgoing_requests = Arc::new(AtomicUsize::new(0));
        let (unblock_first_prepare, first_prepare_blocked) =
            futures::channel::oneshot::channel::<()>();
        let mut first_prepare_blocked = Some(first_prepare_blocked);
        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            let prepare_requests = prepare_requests.clone();
            move |_, _| {
                prepare_requests.fetch_add(1, Ordering::AcqRel);
                let blocked = first_prepare_blocked.take();
                let uri = uri.clone();
                async move {
                    if let Some(blocked) = blocked {
                        blocked.await.ok();
                    }
                    Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)]))
                }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            let uri = test_uri.clone();
            let incoming_requests = incoming_requests.clone();
            move |_, _| {
                incoming_requests.fetch_add(1, Ordering::AcqRel);
                let uri = uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            let outgoing_requests = outgoing_requests.clone();
            move |_, _| {
                outgoing_requests.fetch_add(1, Ordering::AcqRel);
                let uri = test_uri.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                        to: make_lsp_call_hierarchy_item("leaf", uri, 0),
                        from_ranges: Vec::new(),
                    }]))
                }
            }
        });
        let active_modal = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
        };
        let request_counts = || {
            (
                prepare_requests.load(Ordering::Acquire),
                incoming_requests.load(Ordering::Acquire),
                outgoing_requests.load(Ordering::Acquire),
            )
        };

        fake_server.start_progress("indexing").await;
        cx.executor().run_until_parked();
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let pending_modal = active_modal(cx).expect("modal should be open");
        assert_eq!(
            pending_modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.state),
            FetchState::Loading
        );
        assert_eq!(request_counts(), (1, 0, 0));

        fake_server.end_progress("indexing");
        cx.executor().run_until_parked();
        assert_eq!(
            request_counts(),
            (1, 0, 0),
            "finished server work should not restart the pending preparation"
        );

        cx.dispatch_action(menu::Cancel);
        cx.executor().run_until_parked();
        assert_eq!(active_modal(cx), None);
        assert_eq!(
            unblock_first_prepare.send(()),
            Err(()),
            "dismissing should cancel the pending preparation"
        );
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.executor().run_until_parked();
        assert_eq!(
            active_modal(cx),
            None,
            "a dismissed pending hierarchy should not be kept for reopening"
        );
        assert_eq!(request_counts(), (1, 0, 0));

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let loaded_modal = active_modal(cx).expect("modal should be open");
        assert_eq!(request_counts(), (2, 1, 0));

        cx.dispatch_action(menu::Cancel);
        cx.executor().run_until_parked();
        assert_eq!(active_modal(cx), None);
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.executor().run_until_parked();
        assert_eq!(
            active_modal(cx),
            Some(loaded_modal.clone()),
            "a loaded hierarchy should stay reopenable"
        );
        loaded_modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.root_item.as_ref().map(|item| item.name.as_str()),
                Some("helper")
            );
            assert_eq!(delegate.calls[0].item.name, "main");
        });
        assert_eq!(request_counts(), (2, 1, 0));

        cx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleDirection), cx);
            window.dispatch_action(Box::new(menu::Cancel), cx);
        });
        cx.executor().run_until_parked();
        assert_eq!(active_modal(cx), None);
        assert_eq!(
            request_counts(),
            (2, 1, 0),
            "closing before the calls are requested should not request them"
        );
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.executor().run_until_parked();
        assert_eq!(
            active_modal(cx),
            None,
            "a hierarchy closed while loading calls should not be kept for reopening"
        );
        assert_eq!(request_counts(), (2, 1, 0));
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_no_symbol(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, _test_uri, cx) = setup_modal_test("fn main() {}\n", cx).await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(
            move |_, _| async move { Ok(Some(Vec::new())) },
        );

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.state, FetchState::NoSymbol);
            assert_eq!(delegate.calls.len(), 0);
        });

        cx.dispatch_action(menu::Cancel);
        cx.executor().run_until_parked();
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.executor().run_until_parked();
        assert_eq!(
            workspace.update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            }),
            None,
            "a hierarchy without a symbol should not be kept for reopening"
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_modal_groups_call_sites(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, fake_server, test_uri, cx) = setup_modal_test(
            "fn main() { helper(); helper(); helper(); }\nfn helper() {}\n",
            cx,
        )
        .await;

        fake_server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let uri = test_uri.clone();
            move |_, _| {
                let uri = uri.clone();
                async move { Ok(Some(vec![make_lsp_call_hierarchy_item("helper", uri, 1)])) }
            }
        });
        fake_server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            move |_, _| {
                let uri = test_uri.clone();
                let site = |start: u32, end: u32| lsp::Range {
                    start: lsp::Position {
                        line: 0,
                        character: start,
                    },
                    end: lsp::Position {
                        line: 0,
                        character: end,
                    },
                };
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: make_lsp_call_hierarchy_item("main", uri, 0),
                        from_ranges: vec![site(22, 28), site(12, 18), site(32, 38)],
                    }]))
                }
            }
        });

        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();

        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal should be open");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.calls.len(),
                1,
                "call sites should be grouped per caller"
            );
            let call = &delegate.calls[0];
            assert_eq!(call.item.name, "main");
            assert_eq!(call.site_count, 3);
            let target_start = call
                .target
                .range
                .start
                .to_point(&call.target.buffer.read(cx).snapshot());
            assert_eq!(
                target_start,
                language::Point::new(0, 12),
                "target should be the earliest call site"
            );
            let path = compute_call_display(call, cx)
                .path
                .expect("path should be present");
            assert!(
                path.ends_with(":1 (3 calls)"),
                "path should mention the call site count, got {path:?}"
            );
        });
    }

    fn helper_site(column: u32) -> lsp::Range {
        lsp::Range::new(
            lsp::Position::new(0, column),
            lsp::Position::new(0, column + 6),
        )
    }

    #[gpui::test]
    async fn test_call_hierarchy_retains_distinct_sites_across_records(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) = setup_modal_test(
            "fn main() { helper(); helper(); helper(); }\nfn helper() {}\n",
            cx,
        )
        .await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("helper", uri.clone(), 1);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            let from = make_lsp_call_hierarchy_item("main", uri, 0);
            move |_, _| {
                let from = from.clone();
                async move {
                    Ok(Some(vec![
                        lsp::CallHierarchyIncomingCall {
                            from: from.clone(),
                            from_ranges: vec![helper_site(32), helper_site(12)],
                        },
                        lsp::CallHierarchyIncomingCall {
                            from,
                            from_ranges: vec![helper_site(22), helper_site(12)],
                        },
                    ]))
                }
            }
        });
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.calls.len(), 1, "one caller across LSP records");
            assert_eq!(delegate.calls[0].site_count, 3);
        });

        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "cmd-k s",
                ToggleCallSites,
                Some("CallHierarchyPicker > Picker > Editor"),
            )]);
        });
        cx.simulate_keystrokes("cmd-k s");
        cx.executor().run_until_parked();
        cx.simulate_input("mai");
        cx.executor().run_until_parked();
        cx.dispatch_action(picker::SetPreviewRight);
        for (index, offset) in [12, 22, 32].into_iter().enumerate() {
            if index > 0 {
                cx.dispatch_action(menu::SelectNext);
            }
            cx.executor().run_until_parked();
            modal.read_with(cx, |view, cx| {
                let delegate = &view.picker.read(cx).delegate;
                assert_eq!(delegate.match_count(), 3);
                let preview = delegate
                    .try_get_preview_data_for_match(cx)
                    .expect("preview");
                let target = delegate.selected_target().expect("site");
                assert_eq!(
                    preview.match_location.expect("range").range,
                    offset..offset + 6
                );
                assert_eq!(target.range.start.to_offset(target.buffer.read(cx)), offset);
            });
        }
        cx.dispatch_action(ToggleCallSites);
        cx.dispatch_action(ToggleCallSites);
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            assert_eq!(view.picker.read(cx).delegate.selected_index, 2);
        });

        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.root_stack.len(), 1, "direct recursion must stop");
            assert_eq!(delegate.root_item.as_ref().expect("root").name, "main");
        });
        server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
            move |_, _| async move { Ok(Some(Vec::new())) },
        );
        cx.dispatch_action(ToggleDirection);
        cx.executor().run_until_parked();
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        let editor = modal.read_with(cx, |view, cx| {
            let picker = view.picker.read(cx);
            let delegate = &picker.delegate;
            assert_eq!(picker.query(cx), "mai");
            assert_eq!(delegate.mode, CallHierarchyMode::Incoming);
            assert_eq!(delegate.selected_index, 2);
            assert_eq!(delegate.root_item.as_ref().expect("root").name, "helper");
            delegate.editor.clone()
        });
        assert_eq!(selection_start(&editor, cx), language::Point::new(0, 0));
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        assert_eq!(selection_start(&editor, cx), language::Point::new(0, 32));
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(workspace.active_pane().downgrade(), window, cx)
            })
            .await
            .expect("back");
        cx.executor().run_until_parked();
        assert_eq!(selection_start(&editor, cx), language::Point::new(0, 0));
    }

    fn selection_start(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> language::Point {
        editor.update(cx, |editor, cx| {
            let display = editor.display_snapshot(cx);
            editor.selections.newest::<language::Point>(&display).start
        })
    }

    #[gpui::test]
    async fn test_call_hierarchy_outgoing_keeps_declaration_separate(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) = setup_modal_test("fn main() { helper(); }\n", cx).await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("main", uri, 0);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        let uri = lsp::Uri::from_file_path(path!("/test/src/external.rs")).expect("file URI");
        server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>({
            let to = make_lsp_call_hierarchy_item("helper", uri, 0);
            move |_, _| {
                let to = to.clone();
                async move {
                    Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                        to,
                        from_ranges: vec![helper_site(12)],
                    }]))
                }
            }
        });
        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            let call = delegate.selected_call().expect("callee");
            assert_eq!(
                call.target.buffer, call.item.buffer,
                "display the callee file"
            );
            assert_eq!(call.target.range, call.item.selection_range);
            assert_eq!(call.sites.len(), 1);
            assert_ne!(call.target.buffer, call.sites[0].buffer);
            let preview = delegate.try_get_preview_data_for_match(cx).expect("declaration preview");
            assert!(matches!(preview.source, picker::PreviewSource::Buffer(buffer) if buffer == call.target.buffer));
            assert_eq!(preview.match_location.expect("declaration").range, 3..9);
        });
        cx.dispatch_action(picker::SetPreviewBelow);
        cx.dispatch_action(CycleCallScope);
        cx.dispatch_action(CycleCallScope);
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.projection.scope, NavigationScope::File);
            assert_eq!(
                delegate.match_count(),
                0,
                "callee declared in a different file"
            );
            assert!(delegate.try_get_preview_data_for_match(cx).is_none());
        });
        cx.dispatch_action(ToggleCallSites);
        cx.executor().run_until_parked();
        let (source, destination) = modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            let preview = delegate
                .try_get_preview_data_for_match(cx)
                .expect("site preview");
            let source = delegate.queried_buffer.as_ref().expect("source");
            assert!(
                matches!(preview.source, picker::PreviewSource::Buffer(buffer) if buffer == *source)
            );
            assert_eq!(preview.match_location.expect("site").range, 12..18);
            (
                delegate.editor.clone(),
                delegate
                    .selected_call()
                    .expect("callee")
                    .item
                    .buffer
                    .clone(),
            )
        });
        cx.dispatch_action(CycleCallScope);
        cx.dispatch_action(ToggleCallSites);
        cx.executor().run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        let target = workspace
            .update(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            .expect("editor");
        assert_ne!(source, target);
        target.read_with(cx, |editor, cx| {
            assert_eq!(editor.buffer().read(cx).as_singleton(), Some(destination));
        });
        assert_eq!(selection_start(&target, cx), language::Point::new(0, 3));
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.go_back(workspace.active_pane().downgrade(), window, cx)
            })
            .await
            .expect("back");
        cx.executor().run_until_parked();
        assert_eq!(
            workspace.update(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx)),
            Some(source)
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_prepare_waits_for_root_choice(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            move |_, _| {
                let uri = uri.clone();
                async move {
                    Ok(Some(vec![
                        make_lsp_call_hierarchy_item("main", uri.clone(), 0),
                        make_lsp_call_hierarchy_item("helper", uri, 1),
                    ]))
                }
            }
        });
        let requests = Arc::new(AtomicUsize::new(0));
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            let requests = requests.clone();
            move |_, _| {
                requests.fetch_add(1, Ordering::AcqRel);
                async move { Ok(Some(vec![])) }
            }
        });
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        assert_eq!(requests.load(Ordering::Acquire), 0);
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert!(delegate.root_item.is_none());
            assert_eq!(delegate.match_count(), 2);
        });
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        assert_eq!(requests.load(Ordering::Acquire), 1);
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(
                delegate.root_item.as_ref().expect("chosen root").name,
                "helper"
            );
            assert!(delegate.calls.is_empty());
        });
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert!(delegate.root_item.is_none());
            assert_eq!(delegate.selected_index, 1);
            assert_eq!(
                delegate.selected_call().expect("selected root").item.name,
                "helper"
            );
        });
        assert_eq!(requests.load(Ordering::Acquire), 1);
    }

    #[gpui::test]
    async fn test_call_hierarchy_ignores_reply_after_source_edit(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("helper", uri.clone(), 1);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        let (release, wait) = futures::channel::oneshot::channel::<()>();
        let mut wait = Some(wait);
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            let from = make_lsp_call_hierarchy_item("main", uri, 0);
            move |_, _| {
                let from = from.clone();
                let wait = wait.take().expect("only one request");
                async move {
                    wait.await?;
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from,
                        from_ranges: vec![helper_site(12)],
                    }]))
                }
            }
        });
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        let editor = modal.read_with(cx, |view, cx| view.picker.read(cx).delegate.editor.clone());
        let start = language::Point::new(0, 0);
        editor.update(cx, |editor, cx| editor.edit([(start..start, " ")], cx));
        let _cancelled = release.send(()).is_err();
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert!(
                delegate.calls.is_empty(),
                "reply refers to the previous source"
            );
            assert_ne!(delegate.state, FetchState::Loaded);
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_routes_selected_server_and_opaque_overload(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, mut receivers, cx) = open_modal_test_editor(
            "fn main() {}\n",
            vec![
                call_hierarchy_adapter(None),
                FakeLspAdapter {
                    name: "second-rust-service",
                    ..call_hierarchy_adapter(None)
                },
            ],
            cx,
        )
        .await;
        let mut servers = Vec::new();
        let mut counts = Vec::new();
        for (service, receiver) in receivers.iter_mut().enumerate() {
            let server = receiver.next().await.expect("server");
            let uri = lsp::Uri::from_file_path(path!("/test/src/main.rs")).expect("file URI");
            server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(move |_, _| {
                let uri = uri.clone();
                async move {
                    let roots = [0, 1, 1]
                        .into_iter()
                        .map(|overload| {
                            let mut item = make_lsp_call_hierarchy_item("main", uri.clone(), 0);
                            item.data = Some(json!([service, overload]));
                            item
                        })
                        .collect();
                    Ok(Some(roots))
                }
            });
            let counter = Arc::new(AtomicUsize::new(0));
            counts.push(counter.clone());
            server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(
                move |params, _| {
                    assert_eq!(
                        params.item.data,
                        Some(json!([service, 1])),
                        "must send data back to the issuing service"
                    );
                    counter.fetch_add(1, Ordering::AcqRel);
                    async move { Ok(Some(vec![])) }
                },
            );
            servers.push(server);
        }
        cx.executor().run_until_parked();
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        let picker = modal.read_with(cx, |view, _| view.picker.clone());
        let index = picker.update_in(cx, |picker, window, cx| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.match_count(), 4);
            let index = delegate
                .calls
                .iter()
                .position(|call| call.item.data == Some(json!([1, 1])))
                .expect("second overload");
            picker.set_selected_index(index, None, true, window, cx);
            index
        });
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        assert_eq!(
            counts
                .iter()
                .map(|counter| counter.load(Ordering::Acquire))
                .collect::<Vec<_>>(),
            [0, 1]
        );
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.selected_index, index);
            assert_eq!(
                picker
                    .delegate
                    .selected_call()
                    .expect("selected route")
                    .item
                    .data,
                Some(json!([1, 1]))
            );
        });
    }

    struct PinnedCalls(SharedString, NavigationResults);
    impl gpui::Global for PinnedCalls {}

    #[gpui::test]
    async fn test_call_hierarchy_pins_only_verified_filtered_sites(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) = setup_modal_test(
            "fn main() { helper(); helper(); }\nfn helper() {}\nfn other() { helper(); }\nfn main2() {}\n", cx
        ).await;
        cx.update(|_, cx| {
            cx.set_global(semantic_results::OpenSemanticResults(
                |workspace, title, results, _, cx| {
                    assert!(results.belongs_to(workspace.project()));
                    assert!(workspace.active_modal::<CallHierarchyView>(cx).is_none());
                    cx.set_global(PinnedCalls(title, results));
                },
            ))
        });
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("helper", uri.clone(), 1);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>({
            move |_, _| {
                let uri = uri.clone();
                async move {
                    let mut overload = make_lsp_call_hierarchy_item("main", uri.clone(), 0);
                    overload.data = Some(json!(1));
                    Ok(Some(vec![
                        lsp::CallHierarchyIncomingCall {
                            from: make_lsp_call_hierarchy_item("main", uri.clone(), 0),
                            from_ranges: vec![helper_site(12), helper_site(22), helper_site(99)],
                        },
                        lsp::CallHierarchyIncomingCall {
                            from: overload,
                            from_ranges: vec![helper_site(12)],
                        },
                        lsp::CallHierarchyIncomingCall {
                            from: make_lsp_call_hierarchy_item("main2", uri.clone(), 3),
                            from_ranges: vec![],
                        },
                        lsp::CallHierarchyIncomingCall {
                            from: make_lsp_call_hierarchy_item("other", uri, 2),
                            from_ranges: vec![lsp::Range::new(
                                lsp::Position::new(2, 13),
                                lsp::Position::new(2, 19),
                            )],
                        },
                    ]))
                }
            }
        });
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        cx.simulate_input("main");
        cx.executor().run_until_parked();
        let source = workspace.update(cx, |workspace, cx| {
            let modal = workspace
                .active_modal::<CallHierarchyView>(cx)
                .expect("modal");
            let delegate = &modal.read(cx).picker.read(cx).delegate;
            assert_eq!(
                delegate.match_count(),
                3,
                "both overloads and a declaration remain"
            );
            delegate.editor.clone()
        });
        cx.dispatch_action(PinCallSites);
        cx.executor().run_until_parked();
        cx.update(|_, cx| {
            let PinnedCalls(title, results) = cx.global::<PinnedCalls>();
            assert!(title.contains("helper"));
            assert_eq!(results.omitted(), 1, "partial result survives pinning");
            let starts = results
                .checked(cx)
                .expect("current sites")
                .iter()
                .map(|location| location.range.start.to_offset(location.buffer.read(cx)))
                .collect::<Vec<_>>();
            assert_eq!(starts, [12, 22]);
        });
        source.update(cx, |editor, cx| {
            let start = language::Point::new(0, 0);
            editor.edit([(start..start, " ")], cx);
        });
        cx.executor().run_until_parked();
        cx.update(|_, cx| assert!(cx.global::<PinnedCalls>().1.checked(cx).is_none()));
    }

    #[gpui::test]
    async fn test_call_hierarchy_failed_request_can_retry_to_true_empty(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) = setup_modal_test("fn main() {}\n", cx).await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("main", uri, 0);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        let mut first = true;
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(
            move |_, _| {
                let fail = std::mem::take(&mut first);
                async move {
                    anyhow::ensure!(!fail, "failed request");
                    Ok(Some(vec![]))
                }
            },
        );
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        modal.read_with(cx, |view, cx| {
            assert_eq!(view.picker.read(cx).delegate.state, FetchState::Failed)
        });
        cx.dispatch_action(menu::Confirm);
        cx.executor().run_until_parked();
        modal.read_with(cx, |view, cx| {
            let delegate = &view.picker.read(cx).delegate;
            assert_eq!(delegate.state, FetchState::Loaded);
            assert_eq!(delegate.match_count(), 0);
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_omits_unverified_files_before_grouping(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"main.rs": source()}))
            .await;
        fs.insert_tree(path!("/other"), json!({"main.rs": source()}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let local = make_call(
            "same",
            path!("/test/main.rs").as_ref(),
            0,
            None,
            &project,
            cx,
        )
        .await;
        let outside = make_call(
            "same",
            path!("/other/main.rs").as_ref(),
            0,
            None,
            &project,
            cx,
        )
        .await;
        cx.update(|cx| {
            let query =
                NavigationQuery::capture(&project, &local.item.buffer, cx).expect("project source");
            let batch = CallBatch::resolve(
                CallHierarchyResponse {
                    items: vec![
                        (outside.item, vec![outside.target.clone()]),
                        (local.item, vec![local.target.clone()]),
                    ],
                    omitted: 0,
                },
                &[],
                Some(&query),
                CallHierarchyMode::Incoming,
                cx,
            )
            .expect("authorized subset");
            assert_eq!(batch.calls.len(), 1);
            assert_eq!(batch.calls[0].sites, vec![local.target.clone()]);
            let results = batch.results.expect("checked results");
            assert!(results.omitted() > 0);
            assert_eq!(
                results.checked(cx),
                Some(std::slice::from_ref(&local.target))
            );
            assert!(results.select([outside.target], cx).is_none());
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_dismiss_does_not_reapply_pending_filter(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) =
            setup_modal_test("fn main() { helper(); }\nfn helper() {}\n", cx).await;
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let root = make_lsp_call_hierarchy_item("helper", uri.clone(), 1);
            move |_, _| {
                let root = root.clone();
                async move { Ok(Some(vec![root])) }
            }
        });
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(
            move |_, _| {
                let from = make_lsp_call_hierarchy_item("main", uri.clone(), 0);
                async move {
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from,
                        from_ranges: vec![helper_site(12)],
                    }]))
                }
            },
        );
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("modal");
        let picker = modal.read_with(cx, |view, _| view.picker.clone());
        let editor = picker.read_with(cx, |picker, _| picker.delegate.editor.clone());
        let pending = picker.update_in(cx, |picker, window, cx| {
            let pending = picker.delegate.update_matches("mai".to_owned(), window, cx);
            picker.cancel(&menu::Cancel, window, cx);
            pending
        });
        pending.await;
        cx.executor().run_until_parked();
        assert!(
            workspace
                .update(cx, |workspace, cx| workspace
                    .active_modal::<CallHierarchyView>(cx))
                .is_none()
        );
        assert!(
            highlighted_display_rows(&editor, cx).is_empty(),
            "closed picker's filter must not scroll the source"
        );
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.executor().run_until_parked();
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.delegate.match_count()),
            1
        );
    }

    #[gpui::test]
    async fn test_call_hierarchy_pin_keeps_chosen_declaration_but_not_filtered_out_documents(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, server, uri, cx) =
            setup_modal_test("fn main() { helper(); extra(); }\n", cx).await;
        cx.update(|_, cx| {
            cx.set_global(semantic_results::OpenSemanticResults(
                |_, title, results, _, cx| cx.set_global(PinnedCalls(title, results)),
            ))
        });
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(move |_, _| {
            let root = make_lsp_call_hierarchy_item("main", uri.clone(), 0);
            async move { Ok(Some(vec![root])) }
        });
        server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
            move |_, _| async move {
                let helper =
                    lsp::Uri::from_file_path(path!("/test/src/external.rs")).expect("helper uri");
                let extra =
                    lsp::Uri::from_file_path(path!("/test/src/extra.rs")).expect("extra uri");
                Ok(Some(vec![
                    lsp::CallHierarchyOutgoingCall {
                        to: make_lsp_call_hierarchy_item("helper", helper, 0),
                        from_ranges: vec![helper_site(12)],
                    },
                    lsp::CallHierarchyOutgoingCall {
                        to: make_lsp_call_hierarchy_item("extra", extra, 0),
                        from_ranges: vec![lsp::Range::new(
                            lsp::Position::new(0, 22),
                            lsp::Position::new(0, 27),
                        )],
                    },
                ]))
            },
        );
        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();
        let (chosen, excluded) = workspace.update(cx, |workspace, cx| {
            let modal = workspace
                .active_modal::<CallHierarchyView>(cx)
                .expect("modal");
            let delegate = &modal.read(cx).picker.read(cx).delegate;
            let buffer = |name| {
                delegate
                    .calls
                    .iter()
                    .find(|call| call.item.name == name)
                    .expect("bound declaration")
                    .item
                    .buffer
                    .clone()
            };
            (buffer("helper"), buffer("extra"))
        });
        cx.simulate_input("helper");
        cx.executor().run_until_parked();
        cx.dispatch_action(PinCallSites);
        cx.executor().run_until_parked();
        let pinned = cx.update(|_, cx| cx.global::<PinnedCalls>().1.clone());
        excluded.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        cx.executor().run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                pinned
                    .checked(cx)
                    .expect("excluded files do not invalidate")
                    .len(),
                1
            )
        });
        chosen.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
        cx.executor().run_until_parked();
        cx.update(|_, cx| {
            assert!(
                pinned.checked(cx).is_none(),
                "callee declaration is part of the evidence"
            )
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_reverse_lookup_is_not_recursion(cx: &mut TestAppContext) {
        init_test(cx);
        let (workspace, server, uri, cx) = setup_modal_test(
            "fn quote() {}\nfn checkout() { quote(); quote(); quote(); }\n",
            cx,
        )
        .await;
        let mut quote = make_lsp_call_hierarchy_item("quote", uri.clone(), 0);
        quote.data = Some(json!("quote"));
        let mut checkout = make_lsp_call_hierarchy_item("checkout", uri, 1);
        checkout.data = Some(json!("checkout"));
        checkout.range.end.character = 44;
        let sites = [16, 25, 34].map(|column| {
            lsp::Range::new(
                lsp::Position::new(1, column),
                lsp::Position::new(1, column + 5),
            )
        });
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let quote = quote.clone();
            move |_, _| {
                let quote = quote.clone();
                async move { Ok(Some(vec![quote])) }
            }
        });
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(
            move |request, _| {
                let checkout = checkout.clone();
                async move {
                    if request.item.data == Some(json!("checkout")) {
                        return Ok(Some(Vec::new()));
                    }
                    assert_eq!(request.item.data, Some(json!("quote")));
                    Ok(Some(vec![lsp::CallHierarchyIncomingCall {
                        from: checkout,
                        from_ranges: sites.to_vec(),
                    }]))
                }
            },
        );
        server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
            move |request, _| {
                let quote = quote.clone();
                async move {
                    if request.item.data == Some(json!("quote")) {
                        return Ok(Some(Vec::new()));
                    }
                    assert_eq!(request.item.data, Some(json!("checkout")));
                    Ok(Some(vec![lsp::CallHierarchyOutgoingCall {
                        to: quote,
                        from_ranges: sites.to_vec(),
                    }]))
                }
            },
        );
        cx.dispatch_action(ShowIncomingCalls);
        cx.executor().run_until_parked();
        let modal = workspace
            .update(cx, |workspace, cx| {
                workspace.active_modal::<CallHierarchyView>(cx)
            })
            .expect("call hierarchy");
        let picker = modal.read_with(cx, |view, _| view.picker.clone());
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        cx.dispatch_action(ToggleDirection);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            let call = delegate.selected_call().expect("checkout calls quote");
            assert_eq!(call.item.name, "quote");
            assert_eq!(call.site_count, 3);
            assert!(
                !delegate.recursive(&call.item),
                "reversing the view does not create a cycle"
            );
        });
        cx.dispatch_action(ToggleCallSites);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Outgoing);
            assert_eq!(delegate.root_item.as_ref().expect("quote").name, "quote");
            assert!(delegate.calls.is_empty());
        });
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, cx| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Outgoing);
            assert_eq!(
                delegate.root_item.as_ref().expect("checkout").name,
                "checkout"
            );
            let selected = delegate.selected_target().expect("second site");
            assert_eq!(
                selected.range.start.to_point(selected.buffer.read(cx)),
                language::Point::new(1, 25)
            );
        });
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.mode, CallHierarchyMode::Incoming);
            assert_eq!(delegate.root_item.as_ref().expect("quote").name, "quote");
            assert_eq!(
                delegate.selected_call().expect("caller").item.name,
                "checkout"
            );
        });

        // Repeatedly crossing the same edge changes the browsing history,
        // but never turns the pair into a mutually recursive call chain.
        for depth in 1..=MAX_CALL_HISTORY {
            cx.dispatch_action(menu::SelectChild);
            cx.executor().run_until_parked();
            cx.dispatch_action(ToggleDirection);
            cx.executor().run_until_parked();
            picker.read_with(cx, |picker, _| {
                let delegate = &picker.delegate;
                assert_eq!(delegate.root_stack.len(), depth);
                assert!(!delegate.recursive(&delegate.selected_call().expect("reverse edge").item));
            });
        }
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.root_stack.len(), MAX_CALL_HISTORY);
            assert!(picker.delegate.try_get_preview_data_for_match(cx).is_some());
        });
        cx.dispatch_action(menu::SelectParent);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            assert_eq!(picker.delegate.root_stack.len(), MAX_CALL_HISTORY - 1);
        });
    }

    #[gpui::test]
    async fn test_call_hierarchy_recursion_requires_the_same_binding_on_one_path(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (workspace, server, uri, cx) =
            setup_modal_test("fn quote() { calc(); }\nfn calc() { quote(); }\n", cx).await;
        let mut quote = make_lsp_call_hierarchy_item("quote", uri.clone(), 0);
        quote.data = Some(json!({"binding": 1}));
        let calc = make_lsp_call_hierarchy_item("calc", uri, 1);
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>({
            let quote = quote.clone();
            move |_, _| {
                let quote = quote.clone();
                async move { Ok(Some(vec![quote])) }
            }
        });
        server.set_request_handler::<lsp::request::CallHierarchyOutgoingCalls, _, _>(
            move |request, _| {
                let quote = quote.clone();
                let calc = calc.clone();
                async move {
                    let targets = if request.item.name == "calc" {
                        let mut other = quote.clone();
                        other.data = Some(json!({"binding": 2}));
                        vec![quote, other]
                    } else if request.item.data == Some(json!({"binding": 1})) {
                        vec![calc]
                    } else {
                        assert_eq!(request.item.data, Some(json!({"binding": 2})));
                        vec![request.item]
                    };
                    Ok(Some(
                        targets
                            .into_iter()
                            .map(|to| lsp::CallHierarchyOutgoingCall {
                                to,
                                from_ranges: vec![],
                            })
                            .collect(),
                    ))
                }
            },
        );
        cx.dispatch_action(ShowOutgoingCalls);
        cx.executor().run_until_parked();
        let picker = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CallHierarchyView>(cx)
                .expect("modal")
                .read(cx)
                .picker
                .clone()
        });
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            let first = &delegate.selected_call().expect("cycle").item;
            assert_eq!(first.data, Some(json!({"binding": 1})));
            assert!(delegate.recursive(first), "quote → calc → quote must stop");
            let mut different_server = first.clone();
            different_server.server_id = LanguageServerId(first.server_id.0 + 1);
            assert!(!delegate.recursive(&different_server));
        });
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.root_stack.len(), 1);
            let other = &delegate.selected_call().expect("overload").item;
            assert_eq!(other.data, Some(json!({"binding": 2})));
            assert!(
                !delegate.recursive(other),
                "different binding remains expandable"
            );
        });
        cx.dispatch_action(menu::SelectChild);
        cx.executor().run_until_parked();
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            assert_eq!(delegate.root_stack.len(), 2);
            assert!(delegate.recursive(&delegate.selected_call().expect("self call").item));
        });
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let _state = AppState::test(cx);
            init(cx);
            editor::init(cx);
        });
    }

    fn rust_lang() -> Arc<Language> {
        Arc::new(Language::new(
            LanguageConfig {
                name: LanguageName::new("Rust"),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["rs".into()],
                    ..LanguageMatcher::default()
                }),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_rust::LANGUAGE.into()),
        ))
    }

    fn rust_lang_with_highlights() -> Arc<Language> {
        let language = Language::new(
            LanguageConfig {
                name: LanguageName::new("Rust"),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["rs".into()],
                    ..LanguageMatcher::default()
                }),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_rust::LANGUAGE.into()),
        )
        .with_highlights_query(
            r#"
            (function_item name: (identifier) @function)
            (function_signature_item name: (identifier) @function)
            (type_identifier) @type
            (lifetime) @lifetime
            "fn" @keyword
            (mutable_specifier) @keyword
            "#,
        )
        .unwrap();
        language.set_theme(&SyntaxTheme::new_test([
            ("function", Hsla::default()),
            ("keyword", Hsla::default()),
            ("type", Hsla::default()),
            ("lifetime", Hsla::default()),
        ]));
        Arc::new(language)
    }

    fn make_lsp_call_hierarchy_item(
        name: &str,
        uri: lsp::Uri,
        line: u32,
    ) -> lsp::CallHierarchyItem {
        lsp::CallHierarchyItem {
            name: name.to_string(),
            kind: lsp::SymbolKind::FUNCTION,
            tags: None,
            detail: Some(format!("fn {name}()")),
            uri,
            range: lsp::Range {
                start: lsp::Position { line, character: 0 },
                end: lsp::Position {
                    line,
                    character: 10,
                },
            },
            selection_range: lsp::Range {
                start: lsp::Position { line, character: 3 },
                end: lsp::Position {
                    line,
                    character: 3 + name.len() as u32,
                },
            },
            data: None,
        }
    }

    fn source() -> String {
        format!("{}\n", "x".repeat(30)).repeat(20)
    }

    async fn make_call(
        name: &str,
        abs_path: &std::path::Path,
        line: u32,
        detail: Option<String>,
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> Call {
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(abs_path, cx))
            .await
            .unwrap();
        let (range, selection_range) = buffer.read_with(cx, |buffer, _| {
            (
                buffer.anchor_after(language::Point::new(line, 0))
                    ..buffer.anchor_before(language::Point::new(line, 10)),
                buffer.anchor_after(language::Point::new(line, 3))
                    ..buffer.anchor_before(language::Point::new(line, 3 + name.len() as u32)),
            )
        });
        let target = Location {
            buffer: buffer.clone(),
            range: selection_range.clone(),
        };
        Call {
            item: CallHierarchyItem {
                buffer,
                server_id: lsp::LanguageServerId(0),
                name: name.to_string(),
                kind: lsp::SymbolKind::FUNCTION,
                detail,
                range,
                selection_range,
                data: None,
            },
            target,
            sites: Vec::new(),
            site_count: 1,
            label: None,
            label_includes_detail: false,
            display: CallDisplay::default(),
        }
    }

    fn highlighted_display_rows(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Vec<u32> {
        editor.update_in(cx, |editor, window, cx| {
            editor
                .highlighted_display_rows(window, cx)
                .into_keys()
                .map(|row| row.0)
                .collect()
        })
    }

    async fn setup_modal_test<'a>(
        source_text: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        lsp::FakeLanguageServer,
        lsp::Uri,
        &'a mut VisualTestContext,
    ) {
        let (workspace, mut fake_servers, cx) =
            open_modal_test_editor(source_text, vec![call_hierarchy_adapter(None)], cx).await;
        let fake_server = fake_servers[0].next().await.unwrap();
        cx.executor().run_until_parked();
        let test_uri = lsp::Uri::from_file_path(path!("/test/src/main.rs")).unwrap();
        (workspace, fake_server, test_uri, cx)
    }

    fn call_hierarchy_adapter(
        initializer: Option<Box<dyn 'static + Send + Sync + Fn(&mut lsp::FakeLanguageServer)>>,
    ) -> FakeLspAdapter {
        FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            initializer,
            ..FakeLspAdapter::default()
        }
    }

    async fn open_modal_test_editor<'a>(
        source_text: &str,
        adapters: Vec<FakeLspAdapter>,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Vec<futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer>>,
        &'a mut VisualTestContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({"src": {"main.rs": source_text, "external.rs": "fn helper() {}\n", "extra.rs": "fn extra() {}\n"}}),
        )
        .await;

        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        project.read_with(cx, |project, _| project.languages().add(rust_lang()));

        let fake_servers = project.read_with(cx, |project, _| {
            adapters
                .into_iter()
                .map(|adapter| project.languages().register_fake_lsp("Rust", adapter))
                .collect::<Vec<_>>()
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        let worktree_id = workspace.update(cx, |workspace, cx| {
            workspace.project().update(cx, |project, cx| {
                project.worktrees(cx).next().unwrap().read(cx).id()
            })
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("src/main.rs")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();

        (workspace, fake_servers, cx)
    }
}
