use crate::{Editor, MultiBufferOffset, Navigated, SelectionEffects, scroll::Autoscroll};
use gpui::{App, Context, Entity, Global, SharedString, Task, Window};
use language::ToOffset as _;
use project::{Location, navigation::NavigationResults};
use workspace::{NavigationEntry, SplitDirection, Workspace};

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
