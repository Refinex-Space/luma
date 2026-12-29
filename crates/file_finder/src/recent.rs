#[cfg(test)]
mod tests;

use std::{cmp::Reverse, path::Path, sync::Arc};

use collections::{HashMap, HashSet};
use editor::Editor;
use file_icons::FileIcons;
use fuzzy_nucleo::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    Action, App, Context, DismissEvent, EntityId, Focusable, Role, Task, WeakEntity, Window,
    actions,
};
use language::{Bias, BufferSnapshot, Point, ToPoint};
use open_path_prompt::file_finder_settings::FileFinderSettings;
use picker::{Picker, PickerDelegate};
use project::{Project, ProjectEntryId, ProjectPath, symbol_index::can_navigate};
use settings::{Settings, SettingsStore};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, Switch, prelude::*};
use util::ResultExt;
use workspace::{MAX_RECENT_SELECTIONS, NavigationEntry, Workspace};

actions!(
    file_finder,
    [
        /// Shows files visited in the current workspace.
        RecentFiles,
        /// Shows recent navigation locations in the current workspace.
        RecentLocations
    ]
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Files,
    Locations,
}

#[derive(Clone)]
enum Location {
    Navigation(NavigationEntry),
    Edit(editor::Anchor),
}

impl Location {
    fn point(&self, snapshot: Option<&BufferSnapshot>) -> Option<Point> {
        let (anchor, fallback) = match self {
            Self::Navigation(entry) => {
                let (anchor, position) = Editor::navigation_location(entry)?;
                (anchor, Some(position))
            }
            Self::Edit(anchor) => (*anchor, None),
        };
        let Some(snapshot) = snapshot else {
            return fallback;
        };
        match anchor {
            editor::Anchor::Min => Some(Point::zero()),
            editor::Anchor::Max => Some(snapshot.max_point()),
            _ => anchor
                .raw_text_anchor()
                .filter(|anchor| snapshot.can_resolve(anchor))
                .map(|anchor| anchor.to_point(snapshot))
                .or_else(|| fallback.map(|point| snapshot.clip_point(point, Bias::Left))),
        }
    }
}

#[derive(Clone)]
struct Target {
    pane: EntityId,
    path: ProjectPath,
    entry: ProjectEntryId,
    location: Option<Location>,
}

impl Target {
    fn is_current(&self, workspace: &Workspace, cx: &App) -> bool {
        workspace.pane_for_entity_id(self.pane).is_some()
            && visible_entry(workspace.project().read(cx), &self.path, cx) == Some(self.entry)
    }
}

fn visible_entry(project: &Project, path: &ProjectPath, cx: &App) -> Option<ProjectEntryId> {
    if !project.is_local()
        || project.is_shared()
        || !project
            .worktree_for_id(path.worktree_id, cx)?
            .read(cx)
            .is_local()
        || !can_navigate(project, path, true, cx)
    {
        return None;
    }
    Some(project.entry_for_path(path, cx)?.id)
}

struct Row {
    target: Target,
    point: Option<Point>,
    directory: SharedString,
    title: SharedString,
    preview: SharedString,
}

impl Row {
    fn candidate(&self, index: usize) -> StringMatchCandidate {
        StringMatchCandidate::new(
            index,
            format!("{}{} {}", self.directory, self.title, self.preview),
        )
    }
}

fn line_preview(snapshot: &BufferSnapshot, point: Point) -> SharedString {
    let start = snapshot.point_to_offset(point);
    let left = snapshot.clip_offset(start - point.column.min(64) as usize, Bias::Left);
    let right = snapshot.clip_offset(
        (start + 160)
            .min(snapshot.point_to_offset(Point::new(point.row, snapshot.line_len(point.row)))),
        Bias::Right,
    );
    let line = snapshot.text_for_range(left..right).collect::<String>();
    line.trim().replace('\t', " ").into()
}

fn recent_rows(workspace: &Workspace, mode: Mode, edited: bool, cx: &App) -> Vec<Row> {
    let project = workspace.project().read(cx);
    if !project.is_local() || project.is_shared() {
        return Vec::new();
    }
    let mut history = Vec::new();
    for pane in workspace.panes() {
        let pane_id = pane.entity_id();
        let pane = pane.read(cx);
        if !edited {
            pane.nav_history()
                .for_each_entry(cx, &mut |entry, (path, _)| {
                    let owner = workspace
                        .pane_for_item_id(entry.item.id())
                        .map_or(pane_id, |owner| owner.entity_id());
                    let location =
                        (mode == Mode::Locations).then(|| Location::Navigation(entry.clone()));
                    history.push((entry.timestamp, owner, path, location));
                });
        }
        if edited || mode == Mode::Files {
            let items = pane
                .items()
                .map(|item| (item.item_id(), item))
                .collect::<HashMap<_, _>>();
            for activation in pane.activation_history() {
                let Some(item) = items.get(&activation.entity_id) else {
                    continue;
                };
                let Some(path) = item.project_path(cx) else {
                    continue;
                };
                if edited {
                    let Some(editor) = item.downcast::<Editor>() else {
                        continue;
                    };
                    let editor = editor.read(cx);
                    if editor.buffer().read(cx).as_singleton().is_none() {
                        continue;
                    }
                    for anchor in editor.recent_edit_anchors().take(MAX_RECENT_SELECTIONS) {
                        let location = (mode == Mode::Locations).then_some(Location::Edit(anchor));
                        history.push((activation.timestamp, pane_id, path.clone(), location));
                        if mode == Mode::Files {
                            break;
                        }
                    }
                } else {
                    history.push((activation.timestamp, pane_id, path, None));
                }
            }
        }
    }
    history.sort_by_key(|(timestamp, ..)| Reverse(*timestamp));
    if !edited && mode == Mode::Files {
        let pane = workspace.active_pane().entity_id();
        history.extend(
            workspace
                .recent_navigation_history_iter(cx)
                .map(|(path, _)| (0, pane, path, None)),
        );
    }

    let (root_ids, roots): (Vec<_>, Vec<_>) = project
        .visible_worktrees(cx)
        .map(|tree| {
            let tree = tree.read(cx);
            (tree.id(), tree.abs_path())
        })
        .unzip();
    let labels = project::git_store::disambiguated_display_names(&roots, project.path_style(cx));
    let root_names = root_ids.into_iter().zip(labels).collect::<HashMap<_, _>>();
    // Language services and other windows can retain a project's buffers
    // after their last tab in this workspace has closed.
    let mut open_buffers = HashSet::default();
    if mode == Mode::Locations {
        open_buffers.extend(
            workspace
                .items_of_type::<Editor>(cx)
                .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton())
                .map(|buffer| buffer.entity_id()),
        );
    }
    let mut seen = HashSet::default();
    let mut files = HashMap::default();
    let mut rows = Vec::new();
    for (_, pane, path, location) in history {
        let file = files.entry(path.clone()).or_insert_with(|| {
            let entry = visible_entry(project, &path, cx)?;
            let root = root_names.get(&path.worktree_id)?.replace('\\', "/");
            let path_label = if path.path.is_empty() {
                root
            } else {
                format!("{root}/{}", path.path.as_unix_str())
            };
            let snapshot = if mode == Mode::Locations {
                project
                    .get_open_buffer(&path, cx)
                    .filter(|buffer| open_buffers.contains(&buffer.entity_id()))
                    .map(|buffer| buffer.read(cx).snapshot())
            } else {
                None
            };
            Some((entry, path_label, snapshot))
        });
        let Some((entry, label, snapshot)) = file else {
            continue;
        };
        let point = match location.as_ref() {
            Some(location) => {
                let Some(point) = location.point(snapshot.as_ref()) else {
                    continue;
                };
                Some(point)
            }
            None => None,
        };
        if !seen.insert((*entry, point)) {
            continue;
        }
        let (directory, name) = label.split_at(label.rfind('/').map_or(0, |index| index + 1));
        let title = match point {
            Some(point) => format!("{name}:{}:{}", point.row + 1, point.column + 1),
            None => name.to_owned(),
        };
        let preview = point
            .zip(snapshot.as_ref())
            .map(|(point, snapshot)| line_preview(snapshot, point))
            .unwrap_or_default();
        rows.push(Row {
            target: Target {
                path,
                entry: *entry,
                pane,
                location,
            },
            point,
            title: title.into(),
            directory: directory.to_owned().into(),
            preview,
        });
    }
    if mode == Mode::Files
        && let Some(active) = workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx))
    {
        rows.sort_by_key(|row| row.target.path == active);
    }
    rows
}

struct RecentPicker {
    workspace: WeakEntity<Workspace>,
    mode: Mode,
    edited: bool,
    rows: Vec<Row>,
    matches: Vec<StringMatch>,
    match_revision: usize,
    selected: Option<usize>,
    opening: Option<Task<()>>,
    error: Option<&'static str>,
}

pub(super) fn register(workspace: &mut Workspace) {
    workspace
        .register_action(|workspace, _: &RecentFiles, window, cx| {
            RecentPicker::show(workspace, Mode::Files, window, cx);
        })
        .register_action(|workspace, _: &RecentLocations, window, cx| {
            RecentPicker::show(workspace, Mode::Locations, window, cx);
        });
}

impl RecentPicker {
    fn show(
        workspace: &mut Workspace,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(picker) = workspace.active_modal::<Picker<Self>>(cx) {
            picker.update(cx, |picker, cx| {
                let delegate = &mut picker.delegate;
                delegate.edited = delegate.mode == mode && !delegate.edited;
                delegate.mode = mode;
                delegate.rows = recent_rows(workspace, mode, delegate.edited, cx);
                picker.refresh_placeholder(window, cx);
                picker.refresh(window, cx);
            });
            return;
        }
        let project = workspace.project().clone();
        let delegate = Self {
            workspace: cx.weak_entity(),
            mode,
            edited: false,
            rows: recent_rows(workspace, mode, false, cx),
            matches: Vec::new(),
            match_revision: 0,
            selected: None,
            opening: None,
            error: None,
        };
        workspace.toggle_modal(window, cx, move |window, cx: &mut Context<Picker<Self>>| {
            cx.subscribe_in(&project, window, |picker, _, event, window, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeRemoved(_)
                        | project::Event::WorktreeUpdatedEntries(..)
                        | project::Event::WorktreePathsChanged { .. }
                        | project::Event::RemoteIdChanged(_)
                        | project::Event::Closed
                ) {
                    Self::prune(picker, window, cx);
                }
            })
            .detach();
            cx.observe_global_in::<SettingsStore>(window, Self::prune)
                .detach();
            let width = (window.viewport_size().width - px(24.))
                .min(rems(42.).to_pixels(window.rem_size()))
                .max(px(1.));
            Picker::uniform_list(delegate, window, cx)
                .initial_width(Rems::from_pixels(width, window))
                .reopenable(false, cx)
        });
    }

    fn prune(picker: &mut Picker<Self>, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let delegate = &mut picker.delegate;
        let Some(workspace) = delegate.workspace.upgrade() else {
            picker.retire(cx);
            return;
        };
        let workspace = workspace.read(cx);
        let previous = delegate
            .selected
            .and_then(|index| delegate.row(index))
            .map(|row| (row.target.entry, row.point));
        let count = delegate.rows.len();
        delegate
            .rows
            .retain(|row| row.target.is_current(workspace, cx));
        if delegate.rows.len() == count {
            return;
        }
        picker.refresh(window, cx);
        if let Some(previous) = previous {
            let delegate = &mut picker.delegate;
            if let Some(index) = delegate.matches.iter().position(|hit| {
                delegate
                    .rows
                    .get(hit.candidate_id)
                    .is_some_and(|row| (row.target.entry, row.point) == previous)
            }) {
                picker.set_selected_index(index, None, true, window, cx);
            } else {
                // A queued Enter must not activate the row that moved into a removed slot.
                delegate.selected = None;
                delegate.error = Some(ui::t("This file is no longer available"));
            }
        } else {
            picker.delegate.selected = None;
        }
    }

    fn row(&self, index: usize) -> Option<&Row> {
        self.rows.get(self.matches.get(index)?.candidate_id)
    }

    fn activate(
        target: &Target,
        prepared: workspace::PreparedHistoryItem,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> anyhow::Result<()> {
        let original = workspace.active_item(cx).map(|item| item.item_id());
        let item = workspace.activate_history_item(prepared, window, cx)?;
        let Some(location) = &target.location else {
            return Ok(());
        };
        let Some(editor) = item.downcast::<Editor>() else {
            anyhow::bail!("history target is no longer an editor");
        };
        let point = editor.update(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).as_singleton()?;
            let snapshot = buffer.read(cx).snapshot();
            let point = location.point(Some(&snapshot))?;
            if original == Some(item.item_id())
                && editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx))
                    .head()
                    != point
            {
                // Reactivating the same tab does not call Item::deactivated.
                editor.create_nav_history_entry(cx);
            }
            Some(point)
        });
        let Some(point) = point else {
            anyhow::bail!("history location is no longer valid");
        };
        if let Location::Navigation(entry) = location
            && let Some(data) = &entry.data
        {
            item.navigate(data.clone(), window, cx);
        } else {
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_point_silently(point, window, cx)
            });
        }
        Ok(())
    }
}

impl PickerDelegate for RecentPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "recent navigation"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn match_revision(&self) -> Option<usize> {
        Some(self.match_revision)
    }

    fn selected_index(&self) -> usize {
        self.selected.unwrap_or(0)
    }

    fn select_on_hover(&self) -> bool {
        self.selected.is_some() && self.opening.is_none()
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.selected != Some(index) && index < self.matches.len() {
            self.opening = None;
            self.selected = Some(index);
            self.error = None;
            cx.notify();
        }
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        match self.mode {
            Mode::Files => ui::t("Recent Files").into(),
            Mode::Locations => ui::t("Recent Locations").into(),
        }
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(
            match self.mode {
                _ if !self.rows.is_empty() => ui::t("No matches"),
                _ if self.edited => ui::t("No recent edits"),
                Mode::Files => ui::t("No recent files"),
                Mode::Locations => ui::t("No recent locations"),
            }
            .into(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.match_revision = self.match_revision.wrapping_add(1);
        self.opening = None;
        self.error = None;
        let candidates = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| row.candidate(index))
            .collect::<Vec<_>>();
        self.matches = match_strings(
            &candidates,
            &query.trim().replace('\\', "/"),
            Default::default(),
        );
        self.matches.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.candidate_id.cmp(&right.candidate_id))
        });
        self.selected = (!self.matches.is_empty()).then_some(0);
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.opening.is_some() {
            return;
        }
        let Some(target) = self
            .selected
            .and_then(|index| self.row(index))
            .map(|row| row.target.clone())
        else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            return;
        };
        if !target.is_current(workspace.read(cx), cx) {
            self.error = Some(ui::t("This file is no longer available"));
            cx.notify();
            return;
        }
        let prepare = workspace.update(cx, |workspace, cx| {
            workspace.prepare_history_item(
                target.pane,
                target.path.clone(),
                target.entry,
                window,
                cx,
            )
        });
        let workspace = workspace.downgrade();
        self.error = None;
        self.opening = Some(cx.spawn_in(window, async move |picker, cx| {
            let prepared = prepare.await;
            picker
                .update_in(cx, |picker, window, cx| {
                    picker.delegate.opening = None;
                    let Some(workspace) = workspace.upgrade() else {
                        return;
                    };
                    if !picker.focus_handle(cx).contains_focused(window, cx)
                        || workspace.read(cx).active_modal::<Picker<Self>>(cx).as_ref()
                            != Some(&cx.entity())
                    {
                        return;
                    }
                    if !target.is_current(workspace.read(cx), cx) {
                        picker.delegate.error = Some(ui::t("This file is no longer available"));
                    } else if prepared
                        .and_then(|prepared| {
                            workspace.update(cx, |workspace, cx| {
                                Self::activate(&target, prepared, workspace, window, cx)
                            })
                        })
                        .is_err()
                    {
                        picker.delegate.error = Some(ui::t("Failed to open file"));
                    } else {
                        cx.emit(DismissEvent);
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.opening = None;
    }

    fn searchbar_trailer(
        &self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let action: &'static dyn Action = match self.mode {
            Mode::Files => &RecentFiles,
            Mode::Locations => &RecentLocations,
        };
        let label = ui::t("Edited in open files");
        let binding = window
            .focused(cx)
            .filter(|_| window.viewport_size().width > px(580.))
            .map(|focus| ui::KeyBinding::for_action_in(action, &focus, cx));
        Some(
            div()
                .debug_selector(|| "recent-edits-filter".into())
                .flex_none()
                .child(
                    Switch::new("recent-edits", self.edited.into())
                        .label(label)
                        .label_position(ui::SwitchLabelPosition::Start)
                        .key_binding(binding)
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(action.boxed_clone(), cx)
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_footer(&self, _: &mut Window, _: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let (message, role, color) = if let Some(error) = self.error {
            (error, Role::Alert, Color::Error)
        } else if self.opening.is_some() {
            (ui::t("Opening…"), Role::Status, Color::Muted)
        } else {
            return None;
        };
        Some(
            div()
                .id("recent-status")
                .role(role)
                .aria_label(message)
                .px_3()
                .py_1()
                .child(Label::new(message).size(LabelSize::Small).color(color))
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let row = self.row(index)?;
        let hit = self.matches.get(index)?;
        let selected = selected && self.selected.is_some();
        let label = |text: &SharedString, offset: usize| {
            let positions = hit
                .positions
                .iter()
                .filter_map(|position| {
                    position
                        .checked_sub(offset)
                        .filter(|position| *position < text.len())
                })
                .collect::<Vec<_>>();
            HighlightedLabel::new(text.clone(), positions)
        };
        let icon = FileFinderSettings::get_global(cx).file_icons.then(|| {
            FileIcons::get_icon(Path::new(row.target.path.path.as_unix_str()), cx)
                .map(Icon::from_path)
                .unwrap_or_else(|| Icon::new(IconName::File))
                .size(IconSize::Small)
                .color(Color::Muted)
        });
        let has_preview = !row.preview.is_empty();
        let line = h_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .child(
                div()
                    .max_w(relative(if self.mode == Mode::Locations && !has_preview {
                        1.
                    } else {
                        0.66
                    }))
                    .min_w_0()
                    .truncate()
                    .child(label(&row.title, row.directory.len()).truncate_middle()),
            )
            .when(self.mode == Mode::Files || has_preview, |line| {
                line.child(
                    label(&row.directory, 0)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_1()
                        .truncate_start(),
                )
            });
        Some(
            ListItem::new(index)
                .aria_role(Role::ListBoxOption)
                .aria_label(hit.string.clone())
                .when(selected, |item| item.aria_active_descendant())
                .spacing(ListItemSpacing::Sparse)
                .inset(true)
                .toggle_state(selected)
                .start_slot::<Icon>(icon)
                .child(
                    v_flex()
                        .debug_selector(move || format!("recent-row-{index}"))
                        .w_full()
                        .min_w_0()
                        .child(line)
                        .when(self.mode == Mode::Locations, |this| {
                            let detail = if has_preview {
                                label(&row.preview, row.directory.len() + row.title.len() + 1)
                                    .truncate()
                            } else {
                                label(&row.directory, 0).truncate_start()
                            };
                            this.child(detail.color(Color::Muted).size(LabelSize::Small))
                        }),
                ),
        )
    }
}
