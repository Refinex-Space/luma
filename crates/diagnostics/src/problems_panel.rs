use std::{collections::BTreeMap, ops::Range, rc::Rc};

use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, Role, ScrollStrategy, Subscription, Task,
    UniformListScrollHandle, WeakEntity, WeakFocusHandle, uniform_list,
};
use language::{Buffer, BufferEvent, Diagnostic, PointUtf16};
use lsp::{DiagnosticSeverity, LanguageServerId};
use project::{
    Project, ProjectPath,
    symbol_index::can_inspect_source,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use text::{BufferId, OffsetRangeExt as _};
use ui::{Divider, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelActivity, PanelCount, PanelEvent, PanelStatus},
};

use crate::{Deploy, ToggleProblems};

pub(super) fn register(
    workspace: &mut Workspace,
    window: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    let Some(window) = window else { return };
    let owner = cx.weak_entity();
    let project = workspace.project().clone();
    let panel = cx.new(|cx| ProblemsPanel {
        workspace: owner,
        project,
        focus: cx.focus_handle(),
        previous: None,
        active: false,
        zoomed: false,
        scope: Scope::Current,
        current: None,
        files: BTreeMap::new(),
        rows: Vec::new(),
        selected: None,
        scroll: UniformListScrollHandle::new(),
        subscriptions: Vec::new(),
        opening: None,
        failure: None,
        checking: false,
        count: 0,
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleProblems, window, cx| {
        if let Some(panel) = workspace.panel::<ProblemsPanel>(cx) {
            panel.update(cx, |panel, cx| {
                if !panel.focus.contains_focused(window, cx) {
                    panel.previous = window.focused(cx).map(|focus| focus.downgrade());
                }
            });
        }
        workspace.toggle_panel_focus::<ProblemsPanel>(window, cx);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Current,
    Project,
}

#[derive(Clone, PartialEq)]
struct Source {
    entry: project::Entry,
    trust: Option<WorktreeTrustVersion>,
}

impl Source {
    fn capture(project: &Project, path: &ProjectPath, cx: &App) -> Option<Self> {
        if !project.is_local() || !can_inspect_source(project, path, false, cx) {
            return None;
        }
        let trust = match TrustedWorktrees::try_get_global(cx) {
            Some(trust) => Some(trust.read(cx).worktree_trust_version(
                &project.worktree_store(),
                path.worktree_id,
                cx,
            )?),
            None => None,
        };
        Some(Self {
            entry: project.entry_for_path(path, cx)?.clone(),
            trust,
        })
    }
}

#[derive(Clone, PartialEq)]
struct Problem {
    path: ProjectPath,
    server: LanguageServerId,
    group: usize,
    severity: DiagnosticSeverity,
    message: SharedString,
    range: Range<PointUtf16>,
}

impl Problem {
    fn new(
        path: &ProjectPath,
        server: LanguageServerId,
        diagnostic: &Diagnostic,
        range: Range<PointUtf16>,
    ) -> Self {
        Self {
            path: path.clone(),
            server,
            group: diagnostic.group_id,
            severity: diagnostic.severity,
            message: diagnostic.message.as_shared_string().clone(),
            range,
        }
    }

    fn location(&self, buffer: &Entity<Buffer>, cx: &App) -> Option<project::Location> {
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.file().is_none_or(|file| {
            file.is_private()
                || file.disk_state().is_deleted()
                || ProjectPath::from_file(file.as_ref(), cx) != self.path
        }) {
            return None;
        }
        let range = snapshot
            .diagnostic_entries_in_range_with_server_id(0..snapshot.len(), false)
            .find_map(|(server, entry)| {
                let diagnostic = &entry.diagnostic;
                (server == self.server
                    && diagnostic.is_primary
                    && diagnostic.group_id == self.group
                    && diagnostic.severity == self.severity
                    && diagnostic.message.as_str() == self.message.as_str()
                    && self.matches_range(&entry.range.to_point_utf16(&snapshot)))
                .then(|| entry.range.clone())
            })?;
        Some(project::Location {
            buffer: buffer.clone(),
            range,
        })
    }

    fn matches_range(&self, live: &Range<PointUtf16>) -> bool {
        // When a file opens, the LSP store expands a point into the adjacent
        // codepoint, using the previous one at EOL. UTF-16 needs up to two units.
        self.range == *live
            || (self.range.start == self.range.end
                && live.start.row == live.end.row
                && (self.range.start == live.start || self.range.start == live.end)
                && live.end.column.saturating_sub(live.start.column) <= 2)
    }

    fn matches(&self, current: &Self) -> bool {
        self.path == current.path
            && self.server == current.server
            && self.group == current.group
            && self.severity == current.severity
            && self.message == current.message
            && self.matches_range(&current.range)
    }

    fn appearance(&self) -> (&'static str, IconName, Color) {
        match self.severity {
            DiagnosticSeverity::ERROR => (ui::t("Error"), IconName::XCircle, Color::Error),
            DiagnosticSeverity::WARNING => (ui::t("Warning"), IconName::Warning, Color::Warning),
            DiagnosticSeverity::INFORMATION => (ui::t("Information"), IconName::Info, Color::Info),
            _ => (ui::t("Hint"), IconName::Info, Color::Hint),
        }
    }
}

struct FileProblems {
    source: Source,
    items: Vec<Rc<Problem>>,
    buffer: Option<BufferId>,
    _subscription: Option<Subscription>,
}

enum Row {
    File(SharedString, usize),
    Problem(Rc<Problem>),
}

impl Row {
    fn problem(&self) -> Option<&Rc<Problem>> {
        match self {
            Self::File(..) => None,
            Self::Problem(problem) => Some(problem),
        }
    }
}

pub struct ProblemsPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    previous: Option<WeakFocusHandle>,
    active: bool,
    zoomed: bool,
    scope: Scope,
    current: Option<ProjectPath>,
    files: BTreeMap<ProjectPath, FileProblems>,
    rows: Vec<Row>,
    selected: Option<usize>,
    scroll: UniformListScrollHandle,
    subscriptions: Vec<Subscription>,
    opening: Option<Task<()>>,
    failure: Option<&'static str>,
    checking: bool,
    count: usize,
}

impl ProblemsPanel {
    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        self.subscriptions
            .push(cx.subscribe(&workspace, |this, workspace, event, cx| {
                if matches!(event, workspace::Event::ActiveItemChanged) {
                    let current = workspace.read(cx).active_project_path(cx);
                    if this.current != current {
                        this.current = current;
                        this.opening = None;
                        if this.scope == Scope::Current {
                            this.rows.clear();
                            this.selected = None;
                            this.refresh(cx);
                        }
                    }
                }
            }));
        self.subscriptions.push(
            cx.subscribe(&self.project, |this, _, event, cx| match event {
                project::Event::DiagnosticsUpdated { paths, .. } => this.refresh_paths(paths, cx),
                project::Event::DiskBasedDiagnosticsStarted { .. }
                | project::Event::DiskBasedDiagnosticsFinished { .. } => {
                    this.checking = this
                        .project
                        .read(cx)
                        .language_servers_running_disk_based_diagnostics(cx)
                        .next()
                        .is_some();
                    cx.notify();
                }
                project::Event::WorktreeUpdatedEntries(root, changes) => {
                    let paths = this
                        .files
                        .keys()
                        .filter(|path| {
                            path.worktree_id == *root
                                && changes
                                    .iter()
                                    .any(|(entry, _, _)| path.path.starts_with(entry))
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    this.refresh_paths(&paths, cx);
                }
                project::Event::LanguageServerRemoved(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeAdded(_)
                | project::Event::WorktreePathsChanged { .. }
                | project::Event::RemoteIdChanged(_)
                | project::Event::Closed => this.refresh(cx),
                _ => {}
            }),
        );
        let buffers = self.project.read(cx).buffer_store().clone();
        self.subscriptions
            .push(cx.subscribe(&buffers, |this, _, event, cx| {
                use project::buffer_store::BufferStoreEvent;
                let path = match event {
                    BufferStoreEvent::BufferDropped(id) => this
                        .files
                        .iter()
                        .find_map(|(path, file)| (file.buffer == Some(*id)).then(|| path.clone())),
                    BufferStoreEvent::BufferAdded(buffer) => buffer
                        .read(cx)
                        .file()
                        .map(|file| ProjectPath::from_file(file.as_ref(), cx))
                        .filter(|path| this.files.contains_key(path)),
                    _ => None,
                };
                if let Some(path) = path {
                    this.refresh_paths(&[path], cx);
                }
            }));
        self.subscriptions
            .push(cx.observe_global::<settings::SettingsStore>(Self::refresh));
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            self.subscriptions
                .push(cx.subscribe(&trust, |this, _, _, cx| this.refresh(cx)));
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        self.opening = None;
        self.failure = None;
        self.files.clear();
        let project = self.project.read(cx);
        self.checking = project
            .language_servers_running_disk_based_diagnostics(cx)
            .next()
            .is_some();
        let paths = match self.scope {
            Scope::Current => self.current.iter().cloned().collect::<Vec<_>>(),
            Scope::Project => project
                .diagnostic_summaries(false, cx)
                .map(|(path, _, _)| path)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        };
        for path in paths {
            self.refresh_file(&path, cx);
        }
        self.rebuild(cx);
    }

    fn refresh_paths(&mut self, paths: &[ProjectPath], cx: &mut Context<Self>) {
        let mut changed = false;
        for path in paths {
            if self.active && (self.scope == Scope::Project || self.current.as_ref() == Some(path))
            {
                self.refresh_file(path, cx);
                changed = true;
            }
        }
        if changed {
            self.rebuild(cx);
        }
    }

    fn refresh_file(&mut self, path: &ProjectPath, cx: &mut Context<Self>) {
        self.files.remove(path);
        let project = self.project.read(cx);
        let Some(source) = Source::capture(project, path, cx) else {
            return;
        };
        let mut items = Vec::new();
        let buffer = project.get_open_buffer(path, cx);
        if let Some(buffer) = &buffer {
            let snapshot = buffer.read(cx).snapshot();
            if snapshot
                .file()
                .is_none_or(|file| file.is_private() || file.disk_state().is_deleted())
            {
                return;
            }
            items.extend(
                snapshot
                    .diagnostic_entries_in_range_with_server_id(0..snapshot.len(), false)
                    .filter(|(_, entry)| entry.diagnostic.is_primary)
                    .map(|(server, entry)| {
                        Problem::new(
                            path,
                            server,
                            &entry.diagnostic,
                            entry.range.to_point_utf16(&snapshot),
                        )
                    }),
            );
        } else {
            let store = project.lsp_store();
            items.extend(
                store
                    .read(cx)
                    .published_diagnostics_for_path(project, path, cx)
                    .map(|(server, entry)| {
                        Problem::new(
                            path,
                            server,
                            &entry.diagnostic,
                            entry.range.start.0..entry.range.end.0,
                        )
                    }),
            );
        }
        if self.scope == Scope::Project {
            items.retain(|item| item.severity <= DiagnosticSeverity::WARNING);
            if items.is_empty() {
                return;
            }
        }
        items.sort_by(|left, right| {
            left.severity
                .cmp(&right.severity)
                .then(left.range.start.cmp(&right.range.start))
                .then(left.message.cmp(&right.message))
                .then(left.server.cmp(&right.server))
        });
        let subscription = buffer.as_ref().map(|buffer| {
            let path = path.clone();
            cx.subscribe(buffer, move |this, _, event, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::DiagnosticsUpdated
                        | BufferEvent::Reloaded
                        | BufferEvent::FileHandleChanged
                ) {
                    this.refresh_paths(std::slice::from_ref(&path), cx);
                }
            })
        });
        self.files.insert(
            path.clone(),
            FileProblems {
                source,
                items: items.into_iter().map(Rc::new).collect(),
                buffer: buffer.map(|buffer| buffer.read(cx).remote_id()),
                _subscription: subscription,
            },
        );
    }

    fn selected_problem(&self) -> Option<&Rc<Problem>> {
        self.rows.get(self.selected?)?.problem()
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let previous = self.selected_problem().cloned();
        // A publication can notify both the buffer and the project. A second
        // refresh must not silently select the replacement of a vanished row.
        let select_first = self.rows.is_empty();
        let (ids, paths): (Vec<_>, Vec<_>) = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| (tree.read(cx).id(), tree.read(cx).abs_path()))
            .unzip();
        let names = project::git_store::disambiguated_display_names(
            &paths,
            self.project.read(cx).path_style(cx),
        );
        let names = ids
            .into_iter()
            .zip(names)
            .collect::<collections::HashMap<_, _>>();
        self.rows.clear();
        self.count = 0;
        for (path, file) in &self.files {
            if file.items.is_empty() {
                continue;
            }
            let Some(root) = names.get(&path.worktree_id) else {
                continue;
            };
            let label = if path.path.is_empty() {
                root.clone()
            } else {
                format!("{root}/{}", path.path.as_unix_str()).into()
            };
            self.count += file.items.len();
            self.rows.push(Row::File(label, file.items.len()));
            self.rows
                .extend(file.items.iter().cloned().map(Row::Problem));
        }
        self.selected = if let Some(previous) = previous {
            self.rows
                .iter()
                .position(|row| row.problem().is_some_and(|item| previous.matches(item)))
        } else if select_first {
            self.rows.iter().position(|row| row.problem().is_some())
        } else {
            None
        };
        if self.selected.is_none() {
            self.opening = None;
        }
        cx.notify();
    }

    fn switch(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.scope != scope {
            self.scope = scope;
            self.rows.clear();
            self.selected = None;
            self.refresh(cx);
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
    }

    fn select(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if let Some(index) = index
            && self.rows.get(index).and_then(Row::problem).is_some()
        {
            if self.selected != Some(index) {
                self.opening = None;
            }
            self.selected = Some(index);
            self.failure = None;
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn navigate(&mut self, forward: bool, boundary: bool, cx: &mut Context<Self>) {
        let mut candidates = self.rows.iter().enumerate().filter_map(|(index, row)| {
            row.problem()?;
            (boundary
                || self.selected.is_none_or(|current| {
                    if forward {
                        index > current
                    } else {
                        index < current
                    }
                }))
            .then_some(index)
        });
        let next = if forward {
            candidates.next()
        } else {
            candidates.next_back()
        };
        self.select(next, cx);
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active || self.opening.is_some() || !self.focus.contains_focused(window, cx) {
            return;
        }
        let Some(problem) = self.selected_problem().cloned() else {
            return;
        };
        let Some(file) = self.files.get(&problem.path) else {
            return;
        };
        let source = file.source.clone();
        if Source::capture(self.project.read(cx), &problem.path, cx).as_ref() != Some(&source) {
            self.refresh_paths(std::slice::from_ref(&problem.path), cx);
            self.failure = Some(ui::t("This file is no longer available"));
            cx.notify();
            return;
        }
        self.failure = None;
        let load = self.project.update(cx, |project, cx| {
            project.open_buffer(problem.path.clone(), cx)
        });
        self.opening = Some(cx.spawn_in(window, async move |panel, cx| {
            let loaded = load.await;
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.opening = None;
                    cx.notify();
                    if !panel.active
                        || !panel.focus.contains_focused(window, cx)
                        || panel
                            .selected_problem()
                            .is_none_or(|current| !problem.matches(current))
                    {
                        return;
                    }
                    let Some(workspace) = panel.workspace.upgrade() else {
                        return;
                    };
                    let owner = workspace.read(cx);
                    if owner.project() != &panel.project
                        || owner.multi_workspace().is_some_and(|multi| {
                            multi
                                .upgrade()
                                .is_none_or(|multi| multi.read(cx).workspace() != &workspace)
                        })
                        || (panel.scope == Scope::Current
                            && owner.active_project_path(cx).as_ref() != Some(&problem.path))
                    {
                        return;
                    }
                    let Ok(buffer) = loaded else {
                        panel.failure = Some(ui::t("Failed to open file"));
                        return;
                    };
                    let project = panel.project.read(cx);
                    if Source::capture(project, &problem.path, cx).as_ref() != Some(&source)
                        || project.get_open_buffer(&problem.path, cx).as_ref() != Some(&buffer)
                    {
                        panel.refresh_paths(std::slice::from_ref(&problem.path), cx);
                        panel.failure = Some(ui::t("This file is no longer available"));
                        return;
                    }
                    let Some(location) = problem.location(&buffer, cx) else {
                        panel.refresh_paths(std::slice::from_ref(&problem.path), cx);
                        panel.failure = Some(ui::t("Results changed. Run the query again."));
                        return;
                    };
                    workspace.update(cx, |workspace, cx| {
                        if editor::semantic_results::open(workspace, location, false, window, cx)
                            == editor::Navigated::No
                        {
                            panel.failure = Some(ui::t("Failed to open file"));
                        }
                    });
                })
                .log_err();
        }));
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.opening = None;
        let workspace = self.workspace.clone();
        let focus = self.focus.clone();
        let previous = self.previous.take();
        cx.emit(PanelEvent::Close);
        window.defer(cx, move |window, cx| {
            if focus.contains_focused(window, cx)
                && let Some(workspace) = workspace.upgrade()
            {
                if let Some(previous) = previous.and_then(|focus| focus.upgrade())
                    && previous.is_rendered(window)
                {
                    window.focus(&previous, cx);
                } else {
                    workspace.update(cx, |workspace, cx| workspace.focus_center_pane(window, cx));
                }
            }
        });
    }

    fn tab(&self, scope: Scope, cx: &Context<Self>) -> impl IntoElement + use<> {
        let (id, label) = match scope {
            Scope::Current => ("problems-current", ui::t("Current File")),
            Scope::Project => ("problems-project", ui::t("Project")),
        };
        let selected = self.scope == scope;
        let accessible_label = if selected {
            format!("{label} ({})", self.count)
        } else {
            label.to_owned()
        };
        let colors = cx.theme().colors();
        h_flex()
            .id(id)
            .debug_selector(move || id.to_string())
            .role(Role::Tab)
            .aria_label(accessible_label)
            .aria_selected(selected)
            .cursor_pointer()
            .h_6()
            .px_2()
            .rounded_sm()
            .when(selected, |tab| tab.bg(colors.element_selected))
            .when(!selected, |tab| {
                tab.hover(|tab| tab.bg(colors.element_hover))
            })
            .child(Label::new(label).size(LabelSize::Small).color(if selected {
                Color::Default
            } else {
                Color::Muted
            }))
            // Reserve the badge slot in both tabs so switching scopes never
            // moves either click target, even when the totals have different widths.
            .child(
                h_flex()
                    .w_6()
                    .flex_none()
                    .justify_center()
                    .when(selected, |slot| {
                        let count = if self.count > 99 {
                            "99+".to_owned()
                        } else {
                            self.count.to_string()
                        };
                        slot.debug_selector(|| "problems-scope-count".to_owned())
                            .child(Label::new(count).size(LabelSize::Small))
                    }),
            )
            .on_click(cx.listener(move |panel, _, window, cx| panel.switch(scope, window, cx)))
    }

    fn header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let label = ui::t("Project Diagnostics");
        h_flex()
            .w_full()
            .h_8()
            .flex_none()
            .min_w_0()
            .px_2()
            .gap_1()
            .child(
                h_flex()
                    .id("problems-scopes")
                    .role(Role::TabList)
                    .aria_label(ui::t("Problems"))
                    .gap_0p5()
                    .child(self.tab(Scope::Current, cx))
                    .child(self.tab(Scope::Project, cx)),
            )
            .child(div().flex_1())
            .when(self.opening.is_some() || self.checking, |bar| {
                let message = if self.opening.is_some() {
                    ui::t("Opening…")
                } else {
                    ui::t("Checking for problems…")
                };
                bar.child(
                    div()
                        .id("problems-progress")
                        .role(Role::Status)
                        .aria_label(message)
                        .child(
                            Icon::new(IconName::Clock)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .tooltip(Tooltip::text(message)),
                )
            })
            .child(
                IconButton::toolbar("problems-full-report", IconName::FileMultiple, label)
                    .tooltip(Tooltip::for_action_title(label, &Deploy))
                    .on_click(|_, window, cx| window.dispatch_action(Deploy.boxed_clone(), cx)),
            )
    }

    fn row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let colors = cx.theme().colors();
        let row = h_flex()
            .id(("problem", index))
            .debug_selector(move || format!("problem-{index}"))
            .w_full()
            .min_w_0()
            .h_7()
            .px_2()
            .gap_1p5()
            .rounded_sm();
        Some(match self.rows.get(index)? {
            Row::File(path, count) => row
                .role(Role::TreeItem)
                .aria_level(1)
                .aria_label(path.clone())
                .child(
                    Icon::new(IconName::File)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(path.clone())
                        .size(LabelSize::Small)
                        .truncate_start(),
                )
                .child(
                    Label::new(count.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                )
                .tooltip(Tooltip::text(path.clone()))
                .into_any_element(),
            Row::Problem(problem) => {
                let problem = problem.clone();
                let selected = self.selected == Some(index);
                let (severity, icon, color) = problem.appearance();
                let start = problem.range.start;
                let coordinates = format!(
                    "{}:{}",
                    start.row.saturating_add(1),
                    start.column.saturating_add(1)
                );
                let message = problem
                    .message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                row.role(Role::TreeItem)
                    .aria_level(2)
                    .aria_label(format!(
                        "{severity} {} {coordinates} {message}",
                        problem.path.path.as_unix_str()
                    ))
                    .aria_selected(selected)
                    .when(selected, |row| {
                        row.aria_active_descendant().bg(colors.element_selected)
                    })
                    .when(!selected, |row| {
                        row.hover(|row| row.bg(colors.element_hover))
                    })
                    .pl_6()
                    .cursor_pointer()
                    .child(Icon::new(icon).color(color).size(IconSize::Small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(message).truncate()),
                    )
                    .child(
                        Label::new(coordinates)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .flex_none(),
                    )
                    .tooltip(Tooltip::text(problem.message.clone()))
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        if panel.rows.get(index).and_then(Row::problem) == Some(&problem) {
                            window.focus(&panel.focus, cx);
                            panel.select(Some(index), cx);
                            panel.confirm(window, cx);
                        }
                    }))
                    .into_any_element()
            }
        })
    }

    fn empty_message(&self, cx: &App) -> &'static str {
        let project = self.project.read(cx);
        if !project.is_local() || project.is_shared() {
            ui::t("Paused in shared or remote projects")
        } else if TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx) {
            ui::t("Project is in Restricted Mode")
        } else if self.scope == Scope::Current && self.current.is_none() {
            ui::t("No active file")
        } else if self.scope == Scope::Current && self.files.is_empty() {
            ui::t("This file is no longer available")
        } else if self.checking {
            ui::t("Checking for problems…")
        } else if self.scope == Scope::Current {
            ui::t("No problems")
        } else {
            ui::t("No errors or warnings reported")
        }
    }
}

impl Render for ProblemsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = v_flex()
            .key_context("ProblemsPanel")
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .on_action(
                cx.listener(|panel, _: &menu::SelectNext, _, cx| panel.navigate(true, false, cx)),
            )
            .on_action(cx.listener(|panel, _: &menu::SelectPrevious, _, cx| {
                panel.navigate(false, false, cx)
            }))
            .on_action(
                cx.listener(|panel, _: &menu::SelectFirst, _, cx| panel.navigate(true, true, cx)),
            )
            .on_action(
                cx.listener(|panel, _: &menu::SelectLast, _, cx| panel.navigate(false, true, cx)),
            )
            .on_action(cx.listener(|panel, _: &menu::SelectParent, window, cx| {
                panel.switch(Scope::Current, window, cx)
            }))
            .on_action(cx.listener(|panel, _: &menu::SelectChild, window, cx| {
                panel.switch(Scope::Project, window, cx)
            }))
            .on_action(
                cx.listener(|panel, _: &menu::Confirm, window, cx| panel.confirm(window, cx)),
            )
            .on_action(cx.listener(|panel, _: &menu::Cancel, window, cx| panel.close(window, cx)))
            .child(self.header(cx))
            .child(Divider::horizontal())
            .when_some(self.failure, |panel, message| {
                panel.child(
                    div()
                        .id("problem-error")
                        .role(Role::Alert)
                        .aria_label(message)
                        .px_2()
                        .child(
                            Label::new(message)
                                .color(Color::Error)
                                .size(LabelSize::Small),
                        ),
                )
            });
        if self.rows.is_empty() {
            let message = self.empty_message(cx);
            return panel.child(
                v_flex()
                    .id("problems-empty")
                    .role(Role::Status)
                    .aria_label(message)
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .px_2()
                    .child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            );
        }
        let list = uniform_list(
            "problems-list",
            self.rows.len(),
            cx.processor(|panel, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| panel.row(index, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .min_h_0()
        .w_full()
        .flex_1();
        panel.child(
            v_flex()
                .id("problems-tree")
                .role(Role::Tree)
                .aria_label(ui::t("Problems"))
                .flex_1()
                .min_h_0()
                .min_w_0()
                .px_1()
                .child(list),
        )
    }
}

impl EventEmitter<PanelEvent> for ProblemsPanel {}

impl Focusable for ProblemsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for ProblemsPanel {
    fn persistent_name() -> &'static str {
        "ProblemsPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn activation_priority(&self) -> u32 {
        6
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(260.)
    }
    fn min_size(&self, _: &Window, _: &App) -> Option<Pixels> {
        Some(px(140.))
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Warning)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Problems"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleProblems)
    }
    fn is_zoomed(&self, _: &Window, _: &App) -> bool {
        self.zoomed
    }
    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
    fn button_status(&self, _: &App) -> PanelStatus {
        PanelStatus {
            activity: if self.checking || self.opening.is_some() {
                PanelActivity::Running
            } else {
                PanelActivity::Idle
            },
            count: (self.count > 0).then_some(PanelCount::Issues(self.count)),
            ..Default::default()
        }
    }
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active == self.active {
            return;
        }
        self.active = active;
        self.subscriptions.clear();
        self.opening = None;
        self.failure = None;
        self.selected = None;
        self.rows.clear();
        self.files.clear();
        self.current = None;
        if !active {
            self.previous = None;
        }
        self.checking = false;
        self.count = 0;
        if active {
            // Dock activation can happen while the workspace itself is being updated.
            cx.defer_in(window, |this, _, cx| {
                if this.active
                    && this.subscriptions.is_empty()
                    && let Some(owner) = this.workspace.upgrade()
                {
                    this.current = owner.read(cx).active_project_path(cx);
                    this.subscribe(cx);
                    this.refresh(cx);
                }
            });
        }
        cx.notify();
    }
}
