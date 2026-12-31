use crate::{
    Editor, EditorEvent, MultiBufferOffset, Navigated, SelectionEffects, scroll::Autoscroll,
};
use collections::HashMap;
use gpui::{App, Context, Entity, Global, SharedString, Task, WeakEntity, Window};
use language::ToOffset as _;
use project::{Location, navigation::NavigationResults};
use workspace::{NavigationEntry, SplitDirection, Toast, Workspace, notifications::NotificationId};

struct PendingLocation {
    task: Task<()>,
    popup: Option<WeakEntity<Editor>>,
}

#[derive(Default)]
struct LocationTasks(HashMap<WeakEntity<Workspace>, PendingLocation>);
impl gpui::Global for LocationTasks {}

struct NavigationProgress;

pub fn show_progress(
    workspace: &mut Workspace,
    message: &'static str,
    cx: &mut Context<Workspace>,
) {
    workspace.show_toast(
        Toast::new(NotificationId::unique::<NavigationProgress>(), message),
        cx,
    );
}

pub(crate) fn cancel(editor: &Editor, cx: &mut Context<Editor>) -> bool {
    let Some(owner) = editor.workspace() else {
        return false;
    };
    let handle = cx.weak_entity();
    if !cx.try_global::<LocationTasks>().is_some_and(|pending| {
        pending
            .0
            .get(&owner.downgrade())
            .is_some_and(|task| !task.task.is_ready() && task.popup.as_ref() == Some(&handle))
    }) {
        return false;
    }
    owner.update(cx, |workspace, cx| cancel_popup(workspace, &handle, cx))
}

pub fn dismiss_progress(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    workspace.dismiss_toast(&NotificationId::unique::<NavigationProgress>(), cx);
}

fn cancel_popup(
    workspace: &mut Workspace,
    editor: &WeakEntity<Editor>,
    cx: &mut Context<Workspace>,
) -> bool {
    let owner = cx.weak_entity();
    let Some(pending) = cx.default_global::<LocationTasks>().0.get_mut(&owner) else {
        return false;
    };
    if pending.task.is_ready() || pending.popup.as_ref() != Some(editor) {
        return false;
    }
    pending.task = Task::ready(());
    pending.popup = None;
    dismiss_progress(workspace, cx);
    true
}

/// Own a pending navigation in its workspace. Pass the initiating editor
/// when focus loss or Escape should also cancel the pending action.
pub fn track(
    workspace: &mut Workspace,
    task: Task<()>,
    popup: Option<WeakEntity<Editor>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // Even the same cursor and document version can have a newer navigation request.
    dismiss_progress(workspace, cx);
    let owner = cx.weak_entity();
    // Returning to the same caret cannot restore a request abandoned
    // during lookup or after confirmation. The picker owns focus in between.
    let task = if let Some(editor) = popup.as_ref().and_then(WeakEntity::upgrade) {
        let selection = *editor.read(cx).selections.newest_anchor();
        let blurred = cx.subscribe(
            &editor,
            move |workspace, editor, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Blurred)
                    || (matches!(event, EditorEvent::SelectionsChanged { local: true })
                        && *editor.read(cx).selections.newest_anchor() != selection)
                {
                    cancel_popup(workspace, &editor.downgrade(), cx);
                }
            },
        );
        let changed = cx.subscribe_self({
            let editor = editor.downgrade();
            move |workspace, event: &workspace::Event, cx| {
                if matches!(event, workspace::Event::ActiveItemChanged)
                    && workspace.active_item_as::<Editor>(cx) != editor.upgrade()
                {
                    cancel_popup(workspace, &editor, cx);
                }
            }
        });
        let deactivated = cx.observe_window_activation(window, {
            let editor = editor.downgrade();
            move |workspace, window, cx| {
                if !window.is_window_active() {
                    cancel_popup(workspace, &editor, cx);
                }
            }
        });
        cx.spawn(async move |_, _| {
            let _subscriptions = (blurred, changed, deactivated);
            task.await;
        })
    } else {
        task
    };
    if cx
        .default_global::<LocationTasks>()
        .0
        .insert(owner.clone(), PendingLocation { task, popup })
        .is_none()
    {
        cx.on_release(move |_, cx| {
            cx.default_global::<LocationTasks>().0.remove(&owner);
        })
        .detach();
    }
}

/// The search crate owns the Find window. The editor and its navigation
/// providers can publish results without taking a dependency on that window.
pub struct OpenSemanticResults(
    pub fn(&mut Workspace, SharedString, NavigationResults, &mut Window, &mut Context<Workspace>),
);

impl Global for OpenSemanticResults {}

pub fn available(cx: &App) -> bool {
    cx.try_global::<OpenSemanticResults>().is_some()
}

pub fn pin(
    workspace: &Entity<Workspace>,
    title: SharedString,
    results: NavigationResults,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = workspace.downgrade();
    window.defer(cx, move |window, cx| {
        let Some(workspace) = workspace.upgrade() else {
            return;
        };
        let Some(show) = cx.try_global::<OpenSemanticResults>().map(|open| open.0) else {
            return;
        };
        if results.can_pin()
            && results.belongs_to(workspace.read(cx).project())
            && results
                .checked(cx)
                .is_some_and(|locations| !locations.is_empty())
        {
            workspace.update(cx, |workspace, cx| {
                show(workspace, title, results, window, cx);
            });
        }
    });
}

/// The owner of a result tab checks its identity immediately before calling
/// this function. No further deferral is allowed between that check and focus.
pub fn open(
    workspace: &mut Workspace,
    location: Location,
    split: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Navigated {
    open_with_origin(workspace, location, None, split, window, cx)
}

fn open_with_origin(
    workspace: &mut Workspace,
    location: Location,
    origin: Option<NavigationEntry>,
    split: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Navigated {
    let buffer = location.buffer.read(cx);
    let snapshot = buffer.as_text_snapshot();
    if buffer
        .file()
        .is_some_and(|file| file.disk_state().is_deleted())
        || !location.range.start.is_valid(snapshot)
        || !location.range.end.is_valid(snapshot)
    {
        return Navigated::No;
    }
    let start = location.range.start.to_offset(snapshot);
    let end = location.range.end.to_offset(snapshot);
    if start > end {
        return Navigated::No;
    }
    let source_pane = workspace.active_pane().clone();
    let source = workspace.active_item_as::<Editor>(cx);
    let current = source.and_then(|editor| {
        editor.update(cx, |editor, cx| {
            editor.create_nav_history_entry(cx);
            editor.navigation_entry(editor.selections.newest_anchor().head(), cx)
        })
    });
    let pane = split.then(|| {
        let history = source_pane.read(cx).fork_nav_history();
        let target = workspace.split_pane(source_pane.clone(), SplitDirection::Right, window, cx);
        target.update(cx, |pane, cx| pane.set_nav_history(history, cx));
        target
    });
    let target = workspace.open_project_item::<Editor>(
        pane.clone(),
        location.buffer,
        true,
        true,
        true,
        false,
        window,
        cx,
    );
    // The focus event updating active_pane is deferred. A revealed tab already
    // has a registered owner, while a new split has not yet registered its item.
    let destination = pane
        .or_else(|| workspace.pane_for(&target))
        .unwrap_or_else(|| source_pane.clone());
    if !split
        && destination != source_pane
        && let Some(current) = &current
    {
        let source = source_pane.read(cx).nav_history().clone();
        let destination = destination.read(cx).nav_history().clone();
        source.transfer_reveal(&destination, current.item.id(), cx);
    }
    let origin = origin.or(current);
    let mut history = destination.read(cx).nav_history_for_item(&target);
    target.update(cx, |editor, cx| {
        let range = MultiBufferOffset(start)..MultiBufferOffset(end);
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::center())
                .nav_history(false)
                .unfold(),
            window,
            cx,
            |selections| selections.select_ranges([range]),
        );
        let destination = editor.navigation_entry(editor.selections.newest_anchor().head(), cx);
        history.push_tag(origin, destination);
    });
    Navigated::Yes
}

impl Editor {
    pub fn open_semantic_location(
        &mut self,
        location: Location,
        results: NavigationResults,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Navigated>> {
        self.open_semantic_location_from(location, results, None, split, window, cx)
    }

    pub fn open_semantic_location_from(
        &mut self,
        location: Location,
        results: NavigationResults,
        origin: Option<NavigationEntry>,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Navigated>> {
        let Some(workspace) = self.workspace() else {
            return Task::ready(Ok(Navigated::No));
        };
        let cursor = self.selections.newest_anchor().head();
        cx.spawn_in(window, async move |editor, cx| {
            cx.update(|window, cx| {
                let Some(editor) = editor.upgrade() else {
                    return Navigated::No;
                };
                if workspace.read(cx).active_item_as::<Editor>(cx).as_ref() != Some(&editor)
                    || editor.read(cx).selections.newest_anchor().head() != cursor
                    || !results.belongs_to(workspace.read(cx).project())
                    || !results
                        .checked(cx)
                        .is_some_and(|items| items.contains(&location))
                {
                    return Navigated::No;
                }
                let location = Location {
                    range: editor.read(cx).range_for_match(&location.range),
                    ..location
                };
                workspace.update(cx, |workspace, cx| {
                    open_with_origin(workspace, location, origin, split, window, cx)
                })
            })
        })
    }
}
