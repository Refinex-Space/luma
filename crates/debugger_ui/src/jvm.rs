pub use editor::actions::ShowJvmIntelligence;
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, PathPromptOptions,
    PromptButton, PromptLevel, ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle,
    WeakEntity, canvas, uniform_list,
};
use language::LocalFile as _;
use project::{
    Event, File, PathChange, Project,
    jvm::{Input, JvmTarget, Kind, Report, Row, Section, check_options},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use text::{OffsetRangeExt as _, ToPointUtf16 as _};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn register(workspace: &mut Workspace, _: &mut Context<Workspace>) {
    workspace.register_action(|workspace, _: &ShowJvmIntelligence, window, cx| {
        let source = active_source(workspace, cx);
        let item = if let Some(item) = workspace.item_of_type::<JvmWorkspace>(cx) {
            workspace.activate_item(&item, true, true, window, cx);
            item
        } else {
            let owner = cx.weak_entity();
            let project = workspace.project().clone();
            let item = cx.new(|cx| JvmWorkspace::new(owner, project, window, cx));
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            item
        };
        if let Some(source) = source {
            item.update(cx, |this, cx| match source {
                Ok(input) => this.inspect(input, None, window, cx),
                Err(message) => {
                    this.switch(Page::Files, window, cx);
                    this.clear_file(message, window, cx);
                }
            });
        }
    });
}

fn active_source(workspace: &Workspace, cx: &App) -> Option<Result<Input, &'static str>> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let editor = editor.read(cx);
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().start, cx)?;
    let document = buffer.read(cx);
    let file = File::from_dyn(document.file())?;
    if file.path.extension() != Some("java") {
        return None;
    }
    if !file.is_local || file.is_private {
        return Some(Err(ui::t("Choose a non-private local Java source file.")));
    }
    if document.is_dirty() || document.has_conflict() {
        return Some(Err(ui::t(
            "Save and compile this Java file before inspecting its bytecode.",
        )));
    }
    Some(Ok(Input::Source {
        path: file.abs_path(cx),
        position: anchor.to_point_utf16(document),
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Files,
    Options,
    Runtime,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Picker,
    Inspect,
    Search,
    Check,
    Authorize,
    Discover,
    Collect,
    Navigate,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Picker => ui::t("Choose a local file…"),
            Self::Inspect => ui::t("Analyzing JVM file…"),
            Self::Search => ui::t("Searching…"),
            Self::Check => ui::t("Checking JVM arguments…"),
            Self::Authorize => ui::t("Waiting for confirmation…"),
            Self::Discover => ui::t("Listing local JVMs…"),
            Self::Collect => ui::t("Reading JVM summary…"),
            Self::Navigate => ui::t("Opening source…"),
        }
    }
}

struct Pending {
    operation: Operation,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Dropping the GPUI future alone cannot interrupt a reader already running on a worker.
        self.cancel.store(true, Ordering::Release);
    }
}

enum Permission {
    Discover,
    Collect {
        list: Arc<Vec<JvmTarget>>,
        index: usize,
    },
}

enum Outcome {
    Dismissed,
    Picked(PathBuf),
    Report(Arc<Report>),
    Approved(Permission),
    Processes(Vec<JvmTarget>),
    Source(project::Location),
}

struct JvmWorkspace {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    compact: bool,
    page: Page,
    file: Option<Input>,
    file_release: Option<u16>,
    file_report: Option<Arc<Report>>,
    secondary: Option<Arc<Report>>,
    options: Entity<InputField>,
    option_release: u16,
    checked_revision: Option<usize>,
    processes: Option<Arc<Vec<JvmTarget>>>,
    target: Option<usize>,
    pending: Option<Pending>,
    error: Option<String>,
    search: Entity<InputField>,
    query: String,
    searching: Option<Pending>,
    section: usize,
    matches: Vec<usize>,
    selected: Option<usize>,
    list_scroll: UniformListScrollHandle,
    section_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
}

impl JvmWorkspace {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe_in(&project, window, |this, project, event, window, cx| {
            let project = project.read(cx);
            match event {
                Event::Closed
                | Event::RemoteIdChanged(_)
                | Event::WorktreeRemoved(_)
                | Event::WorktreePathsChanged { .. } => this.invalidate(window, cx),
                Event::BufferEdited { buffer_id, .. } => {
                    if let Some(buffer) = project.buffer_for_id(*buffer_id, cx)
                        && let Some(file) = File::from_dyn(buffer.read(cx).file())
                        && file.is_local
                        && this.paths().any(|path| path == file.abs_path(cx))
                    {
                        this.clear_file(
                            ui::t("The source changed. Save and recompile it."),
                            window,
                            cx,
                        );
                    }
                }
                Event::WorktreeUpdatedEntries(tree, changes) => {
                    let changed = this.paths().any(|path| {
                        let Some(input) = project.project_path_for_absolute_path(path, cx) else {
                            return false;
                        };
                        input.worktree_id == *tree
                            && changes.iter().any(|(path, _, change)| {
                                *change != PathChange::Loaded && input.path == *path
                            })
                    });
                    if changed {
                        this.clear_file(ui::t("The file changed. Open it again."), window, cx);
                    }
                }
                _ => {}
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let owner = project.read(cx).worktree_store().downgrade();
            cx.subscribe_in(&trust, window, move |this, _, event, window, cx| {
                if let TrustedWorktreesEvent::Restricted(changed, _) = event
                    && *changed == owner
                {
                    this.invalidate(window, cx);
                }
            })
            .detach();
        }
        Self {
            workspace,
            project,
            focus: cx.focus_handle(),
            compact: false,
            page: Page::Files,
            file: None,
            file_release: None,
            file_report: None,
            secondary: None,
            options: Self::options_field(window, cx),
            option_release: 17,
            checked_revision: None,
            processes: None,
            target: None,
            pending: None,
            error: None,
            search: Self::search_field(window, cx),
            query: String::new(),
            searching: None,
            section: 0,
            matches: Vec::new(),
            selected: None,
            list_scroll: UniformListScrollHandle::new(),
            section_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
        }
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        let input = self.file.as_ref().map(|input| match input {
            Input::File(path) | Input::Source { path, .. } => path.as_path(),
        });
        let source = self
            .file_report
            .as_ref()
            .and_then(|report| report.source.as_deref());
        let class = self
            .file_report
            .as_ref()
            .and_then(|report| report.class_path());
        input.into_iter().chain(source).chain(class)
    }

    fn options_field(window: &mut Window, cx: &mut Context<Self>) -> Entity<InputField> {
        let field = cx.new(|cx| {
            InputField::new(window, cx, "-Xms256m -Xmx1g -XX:+UseG1GC")
                .masked(true)
                .tab_index(0)
        });
        let owner = cx.weak_entity();
        field
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        owner
                            .update(cx, |this, cx| {
                                // An edit event may be delivered after the user has already
                                // checked that very revision. Keep no second copy of VM flags.
                                if this.page == Page::Options
                                    && this.checked_revision.is_none_or(|revision| {
                                        Some(revision) != this.option_revision(cx)
                                    })
                                {
                                    this.pending = None;
                                    this.secondary = None;
                                    this.checked_revision = None;
                                    this.error = None;
                                    this.reset_rows();
                                    cx.notify();
                                }
                            })
                            .log_err();
                    }
                }),
                window,
                cx,
            )
            .detach();
        field
    }

    fn option_revision(&self, cx: &App) -> Option<usize> {
        let editor = self
            .options
            .read(cx)
            .editor()
            .as_any()
            .downcast_ref::<Entity<Editor>>()?;
        Some(editor.read(cx).buffer().read(cx).read(cx).edit_count())
    }

    fn search_field(window: &mut Window, cx: &mut Context<Self>) -> Entity<InputField> {
        let field = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search this section…"))
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(0)
        });
        let owner = cx.weak_entity();
        field
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        owner
                            .update(cx, |this, cx| {
                                let text = this.search.read(cx).text(cx);
                                if this.query != text {
                                    this.query = text;
                                    this.filter(None, cx);
                                }
                            })
                            .log_err();
                    }
                }),
                window,
                cx,
            )
            .detach();
        field
    }

    fn allowed(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.is_local()
            && !project.is_shared()
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    }

    fn invalidate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        self.processes = None;
        self.target = None;
        self.secondary = None;
        self.page = Page::Files;
        self.options = Self::options_field(window, cx);
        self.checked_revision = None;
        self.search = Self::search_field(window, cx);
        self.clear_file(
            ui::t("Workspace access changed. Reopen a trusted local file."),
            window,
            cx,
        );
    }

    fn clear_file(&mut self, message: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.file = None;
        self.file_report = None;
        self.file_release = None;
        if self.page == Page::Files {
            self.pending = None;
            self.reset_view(window, cx);
            self.error = Some(message.to_owned());
        }
        cx.notify();
    }

    fn switch(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == page {
            return;
        }
        self.pending = None;
        self.processes = None;
        self.target = None;
        self.secondary = None;
        self.error = None;
        self.page = page;
        self.checked_revision = None;
        self.reset_view(window, cx);
        self.focus.focus(window, cx);
        if page == Page::Files && self.file_report.is_some() {
            self.show_report(cx);
        }
        cx.notify();
    }

    fn reset_rows(&mut self) {
        self.searching = None;
        self.matches.clear();
        self.selected = None;
        self.detail_scroll.set_offset(Default::default());
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn reset_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_rows();
        self.section = 0;
        self.section_scroll.set_offset(Default::default());
        if !self.query.is_empty() {
            self.query.clear();
            self.search
                .read(cx)
                .editor()
                .clone()
                .set_text("", window, cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.pending.take().is_some() {
            self.error = Some(ui::t("Canceled").to_owned());
            cx.notify();
        }
    }

    fn start(
        &mut self,
        operation: Operation,
        cancel: Arc<AtomicBool>,
        work: impl Future<Output = anyhow::Result<Outcome>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let token = cancel.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            cx.update(|window, cx| {
                let target = this
                    .update(cx, |this, cx| {
                        // The backend can also signal cancellation on an early error.
                        if this
                            .pending
                            .as_ref()
                            .is_none_or(|job| !Arc::ptr_eq(&job.cancel, &token))
                        {
                            return None;
                        }
                        this.pending = None;
                        cx.notify();
                        if !this.allowed(cx) {
                            this.invalidate(window, cx);
                            return None;
                        }
                        match result {
                            Ok(Outcome::Dismissed) => {}
                            Ok(Outcome::Picked(path)) => {
                                this.inspect(Input::File(path), None, window, cx)
                            }
                            Ok(Outcome::Report(report)) => {
                                if this.page == Page::Files {
                                    this.file_report = Some(report);
                                } else {
                                    this.secondary = Some(report);
                                }
                                this.show_report(cx);
                            }
                            Ok(Outcome::Approved(permission)) => {
                                this.authorized(permission, window, cx)
                            }
                            Ok(Outcome::Processes(processes)) => {
                                this.processes = Some(Arc::new(processes));
                            }
                            Ok(Outcome::Source(location)) => {
                                return Some((this.workspace.upgrade()?, location));
                            }
                            Err(error) => this.error = Some(error.to_string()),
                        }
                        None
                    })
                    .log_err()
                    .flatten();
                // Activating the editor synchronously deactivates and borrows this item.
                if let Some((workspace, location)) = target {
                    navigate(workspace, location, window, cx);
                }
            })
            .log_err();
        });
        self.pending = Some(Pending {
            operation,
            cancel,
            _task: task,
        });
        cx.notify();
    }

    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allowed(cx) || self.pending.is_some() {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(ui::t("Open Class, JFR, HPROF or thread dump").into()),
        });
        self.start(
            Operation::Picker,
            Arc::default(),
            async move {
                match picker.await {
                    Ok(Ok(Some(paths))) => Ok(paths
                        .into_iter()
                        .next()
                        .map_or(Outcome::Dismissed, Outcome::Picked)),
                    Ok(Ok(None)) | Err(_) => Ok(Outcome::Dismissed),
                    Ok(Err(_)) => anyhow::bail!(ui::t("Could not select a JVM file.")),
                }
            },
            window,
            cx,
        );
    }

    fn inspect(
        &mut self,
        input: Input,
        release: Option<u16>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch(Page::Files, window, cx);
        if !self.allowed(cx) {
            self.invalidate(window, cx);
            return;
        }
        self.pending = None;
        self.file_report = None;
        self.file = Some(input.clone());
        self.file_release = release;
        self.reset_view(window, cx);
        let cancel = Arc::<AtomicBool>::default();
        let request = self.project.update(cx, |project, cx| {
            project.inspect_jvm(input, release, cancel.clone(), cx)
        });
        self.start(
            Operation::Inspect,
            cancel,
            async move { request.await.map(Outcome::Report) },
            window,
            cx,
        );
    }

    fn check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Options || !self.allowed(cx) {
            return;
        }
        self.reset_view(window, cx);
        self.secondary = None;
        let release = self.option_release;
        self.checked_revision = self.option_revision(cx);
        let text = self.options.read(cx).text(cx);
        let request = cx.background_spawn(async move { check_options(release, &text) });
        self.start(
            Operation::Check,
            Arc::default(),
            async move { request.await.map(Outcome::Report) },
            window,
            cx,
        );
    }

    fn confirm(&mut self, discover: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Runtime || !self.allowed(cx) || self.pending.is_some() {
            return;
        }
        let (title, detail, permission) = if discover {
            (
                ui::t("List local JVMs once?"),
                ui::t("Identify local JVMs by process ID, executable path, owner and start time. No arguments, environment variables, attachment or upload.").to_owned(),
                Permission::Discover,
            )
        } else {
            let (Some(list), Some(index)) = (&self.processes, self.target) else {
                return;
            };
            let Some(target) = list.get(index) else {
                return;
            };
            (
                ui::t("Attach to this JVM once?"),
                format!(
                    "PID {} · {}\n{}",
                    target.pid,
                    target.name,
                    ui::t(
                        "jcmd will only read the VM version, uptime, heap and GC summary. This may briefly pause the JVM. No arguments or environment variables are collected. Results stay local."
                    )
                ),
                Permission::Collect {
                    list: list.clone(),
                    index,
                },
            )
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            title,
            Some(&detail),
            &[
                PromptButton::cancel(ui::t("Cancel")),
                PromptButton::new(ui::t("Allow once")),
            ],
            cx,
        );
        self.start(
            Operation::Authorize,
            Arc::default(),
            async move {
                if answer.await == Ok(1) {
                    Ok(Outcome::Approved(permission))
                } else {
                    Ok(Outcome::Dismissed)
                }
            },
            window,
            cx,
        );
    }

    fn authorized(&mut self, permission: Permission, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Runtime {
            return;
        }
        let cancel = Arc::<AtomicBool>::default();
        self.secondary = None;
        self.reset_view(window, cx);
        match permission {
            Permission::Discover => {
                self.processes = None;
                self.target = None;
                let request = self.project.update(cx, |project, cx| {
                    project.jvm_processes(true, cancel.clone(), cx)
                });
                self.start(
                    Operation::Discover,
                    cancel,
                    async move { request.await.map(Outcome::Processes) },
                    window,
                    cx,
                );
            }
            Permission::Collect { list, index } => {
                // A new discovery may reuse the same PID. Approval belongs to one list entry.
                if self.target != Some(index)
                    || !self
                        .processes
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &list))
                {
                    self.error = Some(ui::t("The selected JVM changed. Confirm again.").to_owned());
                    return;
                }
                let Some(target) = list.get(index).cloned() else {
                    return;
                };
                self.target = None;
                self.processes = Some(Arc::new(
                    list.iter()
                        .filter(|other| other.pid != target.pid)
                        .cloned()
                        .collect(),
                ));
                let request = self.project.update(cx, |project, cx| {
                    project.collect_jvm(target, true, cancel.clone(), cx)
                });
                self.start(
                    Operation::Collect,
                    cancel,
                    async move { request.await.map(Outcome::Report) },
                    window,
                    cx,
                );
            }
        }
    }

    fn report(&self) -> Option<&Arc<Report>> {
        if self.page == Page::Files {
            self.file_report.as_ref()
        } else {
            self.secondary.as_ref()
        }
    }

    fn current(&self) -> Option<&Section> {
        self.report()?.sections.get(self.section)
    }

    fn selected_id(&self) -> Option<usize> {
        self.matches.get(self.selected?).copied()
    }

    fn row(&self) -> Option<&Row> {
        self.current()?.rows.get(self.selected_id()?)
    }

    fn source(&self) -> Option<(&Path, u32)> {
        let source = self.report()?.source.as_deref()?;
        Some((source, self.row()?.line.filter(|line| *line > 0)?))
    }

    fn show_report(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.report() else { return };
        let mut section = 0;
        let mut preferred = None;
        if self.page == Page::Files
            && let Some(Input::Source { path, position }) = &self.file
            && let Some(line) = position.row.checked_add(1)
            && report.source.as_ref() == Some(path)
            && let Some((index, code)) = report
                .sections
                .iter()
                .enumerate()
                .find(|(_, section)| section.title == "Bytecode")
        {
            // A method line can have multiple instructions. Never silently pick a nearby line.
            preferred = code
                .rows
                .iter()
                .position(|row| row.line == Some(line) && row.label.parse::<u32>().is_ok());
            if preferred.is_some() {
                section = index;
            }
        }
        self.section = section;
        self.section_scroll.scroll_to_item(section);
        self.filter(preferred, cx);
    }

    fn choose_section(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .report()
            .is_none_or(|report| report.sections.get(index).is_none())
        {
            return;
        }
        self.focus.focus(window, cx);
        self.reset_view(window, cx);
        self.section = index;
        self.section_scroll.scroll_to_item(index);
        self.filter(None, cx);
    }

    fn filter(&mut self, preferred: Option<usize>, cx: &mut Context<Self>) {
        self.reset_rows();
        if self
            .pending
            .as_ref()
            .is_some_and(|job| job.operation == Operation::Navigate)
        {
            self.pending = None;
        }
        cx.notify();
        let Some(report) = self.report().cloned() else {
            return;
        };
        let index = self.section;
        let query = self.query.trim().to_lowercase();
        let cancel = Arc::<AtomicBool>::default();
        let token = cancel.clone();
        let task = cx.background_spawn(async move {
            let Some(section) = report.sections.get(index) else {
                return Vec::new();
            };
            if query.is_empty() {
                return (0..section.rows.len()).collect();
            }
            section
                .rows
                .iter()
                .enumerate()
                .take_while(|_| !token.load(Ordering::Acquire))
                .filter_map(|(id, row)| {
                    let (label, value) = cells(section, row);
                    (label.to_lowercase().contains(&query)
                        || value.to_lowercase().contains(&query)
                        || row.line.is_some_and(|line| line.to_string() == query))
                    .then_some(id)
                })
                .collect()
        });
        let task = cx.spawn(async move |this, cx| {
            let matches = task.await;
            this.update(cx, |this, cx| {
                this.searching = None;
                this.matches = matches;
                let position = preferred
                    .and_then(|id| this.matches.iter().position(|entry| *entry == id))
                    .unwrap_or(0);
                this.select(position, ScrollStrategy::Center, cx);
                cx.notify();
            })
            .log_err();
        });
        self.searching = Some(Pending {
            operation: Operation::Search,
            cancel,
            _task: task,
        });
    }

    fn select(&mut self, position: usize, strategy: ScrollStrategy, cx: &mut Context<Self>) {
        if self.matches.get(position).is_none() {
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|job| job.operation == Operation::Navigate)
        {
            self.pending = None;
        }
        self.selected = Some(position);
        self.detail_scroll.set_offset(Default::default());
        self.list_scroll.scroll_to_item(position, strategy);
        cx.notify();
    }

    fn open_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || !self.allowed(cx) {
            return;
        }
        let (Some(report), Some((_, line))) = (self.report(), self.source()) else {
            return;
        };
        let request = self
            .project
            .update(cx, |project, cx| project.open_jvm_source(report, line, cx));
        self.start(
            Operation::Navigate,
            Arc::default(),
            async move { request.await.map(Outcome::Source) },
            window,
            cx,
        );
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let root = self.focus.is_focused(window);
        let search = self.search.focus_handle(cx).contains_focused(window, cx);
        if key == "escape" {
            if self.pending.is_some() {
                self.cancel(cx);
            } else if !root {
                self.focus.focus(window, cx);
            } else if !self.query.is_empty() {
                self.search.read(cx).editor().clone().clear(window, cx);
            } else {
                return;
            }
        } else if key == "enter"
            && self.page == Page::Options
            && self.options.focus_handle(cx).contains_focused(window, cx)
        {
            self.check(window, cx);
        } else if root || search {
            let processes = self.page == Page::Runtime && self.secondary.is_none();
            let count = if processes {
                self.processes.as_ref().map_or(0, |list| list.len())
            } else {
                self.matches.len()
            };
            let current = if processes {
                self.target
            } else {
                self.selected
            };
            match key {
                "/" if root && self.current().is_some() => {
                    self.search.focus_handle(cx).focus(window, cx)
                }
                "left" | "right" if root && self.current().is_some() => {
                    let index = if key == "left" {
                        self.section.saturating_sub(1)
                    } else {
                        self.section.saturating_add(1)
                    };
                    if index != self.section {
                        self.choose_section(index, window, cx);
                    }
                }
                "up" | "down" | "home" | "end" if count > 0 => {
                    let last = count - 1;
                    let row = match key {
                        "up" => current.unwrap_or(0).saturating_sub(1),
                        "down" => current.map_or(0, |row| row.saturating_add(1).min(last)),
                        "home" if root => 0,
                        "end" if root => last,
                        _ => return,
                    };
                    if processes {
                        self.select_process(row, window, cx);
                    } else {
                        self.select(row, ScrollStrategy::Nearest, cx);
                    }
                }
                "enter" if processes && self.target.is_some() => self.confirm(false, window, cx),
                "enter" if self.source().is_some() => self.open_source(window, cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn select_process(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some()
            || self
                .processes
                .as_ref()
                .is_none_or(|list| list.get(index).is_none())
        {
            return;
        }
        self.focus.focus(window, cx);
        self.target = Some(index);
        self.list_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }
}

pub(super) fn navigate(
    workspace: Entity<Workspace>,
    location: project::Location,
    window: &mut Window,
    cx: &mut App,
) {
    let range = location.range.to_point(location.buffer.read(cx));
    let editor = workspace.update(cx, |workspace, cx| {
        workspace.open_project_item::<Editor>(
            None,
            location.buffer,
            true,
            true,
            true,
            true,
            window,
            cx,
        )
    });
    editor.update(cx, |editor, cx| {
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::center()),
            window,
            cx,
            |selections| selections.select_ranges([range]),
        );
    });
}

fn cells<'a>(section: &Section, row: &'a Row) -> (&'a str, &'a str) {
    match section.title.as_str() {
        "Heap dump" | "Thread dump" | "Recording" | "GC and memory" | "JVM process"
        | "Compatibility" => (ui::t(&row.label), &row.value),
        "Heap histogram" if row.label == "Class" && row.value == "Count / payload (bytes)" => {
            (ui::t(&row.label), ui::t(&row.value))
        }
        "Heap histogram" | "Top frames" if row.label == "Other" => (ui::t("Other"), &row.value),
        _ => (&row.label, &row.value),
    }
}

fn section_title(section: &Section) -> &str {
    match section.title.as_str() {
        "Annotations" => ui::t("Java annotations"),
        title => ui::t(title),
    }
}

fn section_icon(title: &str) -> IconName {
    match title {
        "Bytecode" => IconName::Binary,
        "Class" | "Heap dump" | "Thread dump" | "Recording" | "JVM process" => IconName::Info,
        "Methods" | "Top frames" => IconName::Code,
        "Annotations" => IconName::AtSign,
        "Signatures" => IconName::FileCode,
        "Fields" => IconName::Hash,
        "Constant pool" | "Heap records" => IconName::Database,
        "GC and memory" | "Heap histogram" => IconName::SignalHigh,
        "JVM options" => IconName::Settings,
        "Compatibility" | "JDK API" => IconName::ToolDiagnostics,
        "Thread states" => IconName::Thread,
        _ => IconName::Table,
    }
}

fn small(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn action(id: &'static str, icon: IconName, text: &'static str) -> Button {
    Button::new(id, text)
        .start_icon(Icon::new(icon).size(IconSize::Small))
        .label_size(LabelSize::Small)
        .tab_index(0_isize)
}

fn icon_button(id: &'static str, icon: IconName, text: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .aria_label(text)
        .tooltip(Tooltip::text(text))
        .tab_index(0_isize)
}

fn empty(icon: IconName, message: impl Into<SharedString>) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .p_3()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            Icon::new(icon)
                .color(Color::Muted)
                .size(IconSize::Custom(rems(1.6))),
        )
        .child(
            Label::new(message)
                .color(Color::Muted)
                .text_center()
                .line_clamp(4),
        )
}

impl JvmWorkspace {
    fn choose_release(
        &mut self,
        release: Option<u16>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.page {
            Page::Options => {
                if let Some(release) = release {
                    self.option_release = release;
                    if self.secondary.is_some() || self.pending.is_some() {
                        self.check(window, cx);
                    }
                    cx.notify();
                }
            }
            Page::Files => {
                if let Some(input) = self.file.clone() {
                    self.inspect(input, release, window, cx);
                }
            }
            Page::Runtime => {}
        }
    }

    fn release_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let page = self.page;
        let owner = cx.weak_entity();
        let current = if page == Page::Options {
            Some(self.option_release)
        } else {
            self.file_release
        };
        let automatic = match self.report().and_then(|report| report.target) {
            Some(target) => format!("{} · {target}", ui::t("Auto")),
            None => ui::t("Auto").to_string(),
        };
        let label = format!(
            "{} {}",
            ui::t("Target JDK"),
            current
                .map(|version| version.to_string())
                .unwrap_or(automatic)
        );
        PopoverMenu::new("jvm-release")
            .trigger_with_tooltip(
                Button::new("jvm-release-trigger", label)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize),
                Tooltip::text(ui::t("Check compatibility with a target JDK")),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    let versions = (page == Page::Files)
                        .then_some(None)
                        .into_iter()
                        .chain((8..=25).rev().map(Some));
                    for version in versions {
                        let name = version.map_or_else(
                            || ui::t("Auto").to_string(),
                            |version| format!("JDK {version}"),
                        );
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            name,
                            current == version,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        if this.page == page {
                                            this.choose_release(version, window, cx);
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let mut tabs = h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .px_2()
            .py_1p5()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border);
        for (page, id, title, icon) in [
            (Page::Files, "jvm-files", ui::t("Files"), IconName::FileCode),
            (
                Page::Options,
                "jvm-options",
                ui::t("JVM arguments"),
                IconName::Settings,
            ),
            (
                Page::Runtime,
                "jvm-runtime",
                ui::t("Runtime"),
                IconName::Server,
            ),
        ] {
            let button = Button::new(id, title)
                .label_size(LabelSize::Small)
                .when(!self.compact, |button| {
                    button.start_icon(Icon::new(icon).size(IconSize::Small))
                })
                .toggle_state(self.page == page)
                .tab_index(0_isize)
                .on_click(cx.listener(move |this, _, window, cx| this.switch(page, window, cx)));
            tabs = tabs.child(button);
        }
        tabs = tabs.child(div().flex_1());
        if let Some(pending) = &self.pending {
            tabs = tabs
                .when(!self.compact, |row| {
                    row.child(small(pending.operation.label()))
                })
                .child(
                    action("jvm-cancel", IconName::Stop, ui::t("Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                );
        } else if self.page == Page::Files && self.file.is_some() {
            tabs = tabs
                .child(
                    icon_button("jvm-reload", IconName::RotateCw, ui::t("Analyze again")).on_click(
                        cx.listener(|this, _, window, cx| {
                            if let Some(input) = this.file.clone() {
                                this.inspect(input, this.file_release, window, cx);
                            }
                        }),
                    ),
                )
                .child(self.open_button(cx));
        }
        let mut toolbar = v_flex().flex_none().w_full().min_w_0().child(tabs);
        if self.page == Page::Options {
            toolbar = toolbar.child(
                h_flex()
                    .px_2()
                    .py_2()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .flex_wrap()
                    .child(self.release_menu(cx))
                    .child(div().min_w(px(192.)).flex_1().child(self.options.clone()))
                    .child(
                        action("jvm-check", IconName::Check, ui::t("Check"))
                            .style(ButtonStyle::Outlined)
                            .disabled(self.pending.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.check(window, cx))),
                    ),
            );
        }
        if self.page == Page::Runtime && self.processes.is_some() {
            let pid = self
                .target
                .and_then(|index| self.processes.as_ref()?.get(index))
                .map(|entry| entry.pid);
            toolbar = toolbar.child(
                h_flex()
                    .px_2()
                    .py_1p5()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .flex_wrap()
                    .when(self.secondary.is_some(), |row| {
                        row.child(
                            action("jvm-back", IconName::ArrowLeft, ui::t("Processes"))
                                .disabled(self.pending.is_some())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.secondary = None;
                                    this.error = None;
                                    this.reset_view(window, cx);
                                    if let Some(index) = this.target {
                                        this.select_process(index, window, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .child(self.discover_button(cx))
                    .child(div().flex_1())
                    .when_some(pid, |row, pid| {
                        row.child(
                            Button::new(
                                "jvm-collect",
                                ui::t("Read PID {} summary…").replace("{}", &pid.to_string()),
                            )
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Outlined)
                            .tab_index(0_isize)
                            .disabled(self.pending.is_some())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm(false, window, cx)),
                            ),
                        )
                    }),
            );
        }
        toolbar
    }

    fn open_button(&self, cx: &Context<Self>) -> Button {
        action("jvm-open", IconName::FolderOpen, ui::t("Open file…"))
            .style(ButtonStyle::Outlined)
            .tooltip(Tooltip::text(ui::t(
                "Open Class, JFR, HPROF or thread dump",
            )))
            .disabled(self.pending.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.choose(window, cx)))
    }

    fn discover_button(&self, cx: &Context<Self>) -> Button {
        action("jvm-discover", IconName::Server, ui::t("List local JVMs…"))
            .style(ButtonStyle::Outlined)
            .disabled(self.pending.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.confirm(true, window, cx)))
    }

    fn processes(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(list) = self.processes.as_ref() else {
            return empty(
                IconName::Server,
                ui::t("Process discovery and attachment each require confirmation."),
            )
            .child(self.discover_button(cx));
        };
        if list.is_empty() {
            return empty(IconName::Server, ui::t("No JVMs available in this list"));
        }
        let list =
            uniform_list(
                "jvm-processes",
                list.len(),
                cx.processor(|this, range: Range<usize>, _, cx| {
                    range
                        .filter_map(|index| {
                            let process = this.processes.as_ref()?.get(index)?;
                            let label = format!("PID {} · {}", process.pid, process.name);
                            Some(
                                ListItem::new(("jvm-process", index))
                                    .inset(true)
                                    .rounded()
                                    .height(rems(2.))
                                    .aria_role(gpui::Role::Button)
                                    .aria_label(label.clone())
                                    .tooltip(Tooltip::text(label))
                                    .toggle_state(this.target == Some(index))
                                    .start_slot(div().w(rems(7.)).child(
                                        small(format!("PID {}", process.pid)).buffer_font(cx),
                                    ))
                                    .child(Label::new(process.name.clone()).truncate())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_process(index, window, cx)
                                    })),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.list_scroll)
            .size_full();
        div().flex_1().min_h_0().min_w_0().w_full().p_2().child(
            div()
                .size_full()
                .child(list)
                .vertical_scrollbar_for(&self.list_scroll, window, cx),
        )
    }

    fn sections(
        &self,
        report: &Report,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut sections = v_flex()
            .id("jvm-sections")
            .flex_none()
            .h_full()
            .w(rems(13.5))
            .min_h_0()
            .gap_0p5()
            .p_1p5()
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .overflow_y_scroll()
            .track_scroll(&self.section_scroll);
        for (index, section) in report.sections.iter().enumerate() {
            let title = section_title(section).to_owned();
            let count = section.rows.len();
            let label = format!("{title} · {count}");
            sections = sections.child(
                ListItem::new(("jvm-section", index))
                    .inset(true)
                    .rounded()
                    .height(rems(1.9))
                    .aria_role(gpui::Role::Button)
                    .aria_label(label.clone())
                    .tooltip(Tooltip::text(label))
                    .toggle_state(self.section == index)
                    .start_slot(
                        Icon::new(section_icon(&section.title))
                            .size(IconSize::Small)
                            .color(if self.section == index {
                                Color::Accent
                            } else {
                                Color::Muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(title).size(LabelSize::Small).truncate()),
                    )
                    .end_slot(small(count.to_string()).size(LabelSize::XSmall))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_section(index, window, cx)
                    })),
            );
        }
        sections.vertical_scrollbar_for(&self.section_scroll, window, cx)
    }

    fn section_menu(&self, report: &Arc<Report>, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let owner = cx.weak_entity();
        let current = self.section;
        let title = self
            .current()
            .map(|section| section_title(section))
            .unwrap_or_default()
            .to_owned();
        let report = report.clone();
        PopoverMenu::new("jvm-sections-menu")
            .trigger_with_tooltip(
                Button::new("jvm-section-trigger", title.clone())
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true),
                Tooltip::text(title),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (index, section) in report.sections.iter().enumerate() {
                        let owner = owner.clone();
                        let title = format!("{} · {}", section_title(section), section.rows.len());
                        let report = report.clone();
                        menu = menu.toggleable_entry(
                            title,
                            current == index,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        if this
                                            .report()
                                            .is_some_and(|active| Arc::ptr_eq(active, &report))
                                        {
                                            this.choose_section(index, window, cx);
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn header(&self, report: &Arc<Report>, cx: &Context<Self>) -> Div {
        let icon = match report.kind {
            Kind::Class => IconName::Binary,
            Kind::Heap => IconName::Database,
            Kind::Threads => IconName::Thread,
            Kind::Recording => IconName::Flame,
            Kind::Runtime => IconName::Server,
            Kind::Options => IconName::Settings,
        };
        let mut title = h_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .gap_2()
            .px_3()
            .py_1p5()
            .child(Icon::new(icon).color(Color::Accent).size(IconSize::Small))
            .child(
                div()
                    .id("jvm-title")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .tooltip(Tooltip::text(report.title.clone()))
                    .child(
                        Label::new(report.title.clone())
                            .weight(FontWeight::MEDIUM)
                            .truncate(),
                    ),
            );
        if report.kind == Kind::Class {
            title = title.child(self.release_menu(cx));
        }
        let mut summary = v_flex().min_w_0().flex_none().w_full().child(title);
        if report.omitted > 0 || !report.warnings.is_empty() {
            let mut warnings = report.warnings.clone();
            if report.omitted > 0 {
                warnings
                    .push(ui::t("{} entries omitted").replace("{}", &report.omitted.to_string()));
            }
            summary = summary.child(notice("jvm-warning", warnings.join(" · "), Color::Warning));
        }
        summary
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
    }

    fn row_item(&self, position: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let section = self.current()?;
        let id = *self.matches.get(position)?;
        let row = section.rows.get(id)?;
        let selected = self.selected == Some(position);
        let (label, value) = cells(section, row);
        let bytecode = section.title == "Bytecode";
        let method = bytecode && label.parse::<u32>().is_err();
        let description = match row.line {
            Some(line) => format!("L{line}   {label}   {value}"),
            None => format!("{label}   {value}"),
        };
        let key_color = if method {
            Color::Accent
        } else if section.title == "JDK API" && label.ends_with('✗') {
            Color::Error
        } else if section.title == "JDK API" && label.ends_with('?') {
            Color::Warning
        } else {
            Color::Muted
        };
        let key = small(label.to_owned())
            .buffer_font(cx)
            .color(key_color)
            .truncate();
        let columns = h_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .overflow_hidden()
            .when(bytecode, |columns| {
                columns.child(
                    div().w(rems(3.6)).flex_none().child(
                        small(row.line.map_or_else(String::new, |line| format!("L{line}")))
                            .size(LabelSize::XSmall)
                            .buffer_font(cx)
                            .color(if selected {
                                Color::Accent
                            } else {
                                Color::Muted
                            })
                            .truncate(),
                    ),
                )
            })
            .child(
                div()
                    .flex_none()
                    .when(bytecode, |cell| {
                        cell.w(if self.compact { rems(4.) } else { rems(6.) })
                    })
                    .when(!bytecode, |cell| cell.w(gpui::relative(0.38)))
                    .child(key),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(value.to_owned())
                        .size(LabelSize::Small)
                        .buffer_font(cx)
                        .color(if method { Color::Muted } else { Color::Default })
                        .truncate(),
                ),
            );
        Some(
            ListItem::new(("jvm-row", id))
                .inset(true)
                .rounded()
                .height(rems(1.65))
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |row| {
                    row.aria_active_descendant()
                })
                .child(columns)
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        this.focus.focus(window, cx);
                        if this.matches.get(position) != Some(&id) {
                            return;
                        }
                        this.select(position, ScrollStrategy::Nearest, cx);
                        if event.click_count() == 2 {
                            this.open_source(window, cx);
                        }
                    }),
                ),
        )
    }

    fn detail(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let section = self.current()?;
        let row = self.row()?;
        let (label, value) = cells(section, row);
        let mut title = h_flex().min_w_0().w_full().gap_2().child(
            div().flex_1().min_w_0().child(
                Label::new(label.to_owned())
                    .size(LabelSize::Small)
                    .weight(FontWeight::MEDIUM)
                    .buffer_font(cx)
                    .truncate_middle(),
            ),
        );
        if let Some((source, line)) = self.source() {
            let file = source.file_name().unwrap_or_default().to_string_lossy();
            let name = format!("{file}:{line}");
            let description = format!("{} · {name}", ui::t("Open source"));
            title = title.child(
                Button::new(
                    "jvm-source",
                    if self.compact {
                        format!("L{line}")
                    } else {
                        name
                    },
                )
                .label_size(LabelSize::Small)
                .color(Color::Accent)
                .tab_index(0_isize)
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                .disabled(self.pending.is_some())
                .on_click(cx.listener(|this, _, window, cx| this.open_source(window, cx))),
            );
        } else if let Some(line) = row.line {
            title = title.child(small(format!("L{line}")));
        }
        let detail = div()
            .id("jvm-detail")
            .min_w_0()
            .min_h_0()
            .max_h(rems(5.))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.detail_scroll)
            .child(
                Label::new(value.to_owned())
                    .size(LabelSize::Small)
                    .buffer_font(cx),
            )
            .vertical_scrollbar_for(&self.detail_scroll, window, cx);
        Some(
            v_flex()
                .w_full()
                .min_w_0()
                .flex_none()
                .px_3()
                .py_2()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(title)
                .child(detail),
        )
    }

    fn results(&self, report: &Arc<Report>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(section) = self.current() else {
            return empty(IconName::Info, ui::t("No entries"));
        };
        let mut controls = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1p5()
            .flex_wrap();
        if self.compact {
            controls = controls.child(self.section_menu(report, cx));
        } else {
            controls = controls.child(
                Label::new(section_title(section).to_owned())
                    .weight(FontWeight::MEDIUM)
                    .size(LabelSize::Small),
            );
        }
        controls = controls
            .child(small(format!(
                "{} / {}",
                self.matches.len(),
                section.rows.len()
            )))
            .child(div().flex_1())
            .child(
                div()
                    .flex_1()
                    .min_w(px(192.))
                    .max_w(rems(26.))
                    .child(self.search.clone()),
            )
            .when(!self.query.is_empty(), |row| {
                row.child(
                    icon_button("jvm-clear", IconName::Close, ui::t("Clear search")).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.search.read(cx).editor().clone().clear(window, cx)
                        }),
                    ),
                )
            });
        let mut results = v_flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(controls);
        if self.searching.is_some() {
            return results.child(empty(IconName::Clock, ui::t("Searching…")));
        }
        if self.matches.is_empty() {
            let message = if section.rows.is_empty() {
                ui::t("No entries")
            } else {
                ui::t("No matches")
            };
            return results.child(empty(IconName::MagnifyingGlass, message));
        }
        let list = uniform_list(
            "jvm-results",
            self.matches.len(),
            cx.processor(|this, range: Range<usize>, window, cx| {
                range
                    .filter_map(|position| this.row_item(position, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full();
        results = results.child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .px_1()
                .py_1()
                .child(list)
                .vertical_scrollbar_for(&self.list_scroll, window, cx),
        );
        if let Some(detail) = self.detail(window, cx) {
            results = results.child(detail);
        }
        results
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if let Some(report) = self.report() {
            let mut body = h_flex().flex_1().min_h_0().w_full().min_w_0();
            if !self.compact {
                body = body.child(self.sections(report, window, cx));
            }
            return v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .w_full()
                .child(self.header(report, cx))
                .child(body.child(self.results(report, window, cx)));
        }
        if let Some(job) = &self.pending {
            return empty(IconName::Clock, job.operation.label());
        }
        match self.page {
            Page::Files => empty(
                IconName::Binary,
                ui::t("Choose a compiled class, JFR, HPROF or thread dump in this workspace."),
            )
            .when(self.file.is_none(), |view| view.child(self.open_button(cx))),
            Page::Runtime => self.processes(window, cx),
            Page::Options => empty(
                IconName::Settings,
                ui::t("Check JVM arguments locally without launching Java."),
            ),
        }
    }
}

fn notice(id: &'static str, message: String, color: Color) -> impl IntoElement {
    h_flex()
        .id(id)
        .w_full()
        .flex_none()
        .min_w_0()
        .gap_2()
        .px_3()
        .py_1()
        .tooltip(Tooltip::text(message.clone()))
        .child(
            Icon::new(IconName::Warning)
                .size(IconSize::Small)
                .color(color),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .child(small(message).color(color).line_clamp(2)),
        )
}

impl Render for JvmWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let mut root = v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus)
            .tab_group()
            .key_context("JvmIntelligence")
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(50.).to_pixels(window.rem_size());
                        if narrow != compact {
                            owner.update(cx, |this, cx| {
                                this.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            );
        if !self.allowed(cx) {
            return root.child(empty(
                IconName::Lock,
                ui::t("JVM inspection requires a trusted, local, unshared workspace."),
            ));
        }
        root = root.child(self.toolbar(cx));
        if let Some(error) = &self.error {
            root = root.child(notice("jvm-error", error.clone(), Color::Warning));
        }
        root.child(self.body(window, cx))
    }
}

impl Focusable for JvmWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for JvmWorkspace {}

impl Item for JvmWorkspace {
    type Event = ();

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        if self.page == Page::Runtime {
            self.target = None;
            self.processes = None;
            self.secondary = None;
            self.error = None;
            self.reset_view(window, cx);
        }
        cx.notify();
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("JVM Intelligence").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Binary))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub enum Drive {
    Open(PathBuf),
    Section(usize),
    Search(String),
    Select(usize),
    Source,
    Runtime,
    Cancel,
    Check(u16, String),
    Release(Option<u16>),
    Synthetic(usize),
    Files,
    Options,
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub report: Option<Arc<Report>>,
    pub section: usize,
    pub selected: Option<usize>,
    pub matches: usize,
    pub visible: Vec<usize>,
    pub error: Option<String>,
    pub compact: bool,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<JvmWorkspace>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<JvmWorkspace>(cx)
        .context("JVM Intelligence is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let item = item(workspace, cx)?;
    let this = item.read(cx);
    if this.pending.is_some() || this.searching.is_some() {
        return Ok(None);
    }
    Ok(Some(Snapshot {
        report: this.report().cloned(),
        section: this.section,
        selected: this.selected_id(),
        matches: this.matches.len(),
        visible: this.matches.clone(),
        error: this.error.clone(),
        compact: this.compact,
    }))
}

#[cfg(any(test, feature = "test-support"))]
pub fn drive(
    workspace: &Workspace,
    command: Drive,
    window: &mut Window,
    cx: &mut App,
) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    item(workspace, cx)?.update(cx, |this, cx| {
        this.focus.focus(window, cx);
        match command {
            Drive::Open(path) => this.inspect(Input::File(path), None, window, cx),
            Drive::Section(index) => {
                ensure!(
                    this.report()
                        .is_some_and(|report| report.sections.get(index).is_some()),
                    "Invalid section"
                );
                this.choose_section(index, window, cx);
            }
            Drive::Search(query) => {
                this.search
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&query, window, cx);
                this.query = query;
                this.filter(None, cx);
            }
            Drive::Select(index) => {
                let position = this
                    .matches
                    .iter()
                    .position(|id| *id == index)
                    .context("Row is not visible")?;
                this.select(position, ScrollStrategy::Center, cx);
            }
            Drive::Source => {
                ensure!(this.source().is_some(), "No mapped source line");
                this.open_source(window, cx);
            }
            Drive::Runtime => this.switch(Page::Runtime, window, cx),
            Drive::Cancel => this.cancel(cx),
            Drive::Check(release, arguments) => {
                this.switch(Page::Options, window, cx);
                this.option_release = release;
                this.options
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&arguments, window, cx);
                this.check(window, cx);
            }
            Drive::Release(release) => this.choose_release(release, window, cx),
            Drive::Synthetic(count) => {
                this.switch(Page::Files, window, cx);
                this.clear_file("", window, cx);
                this.error = None;
                this.file_report = Some(Report::synthetic(count));
                this.show_report(cx);
            }
            Drive::Files => this.switch(Page::Files, window, cx),
            Drive::Options => this.switch(Page::Options, window, cx),
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle};
    use workspace::MultiWorkspace;

    async fn workspace(cx: &mut TestAppContext) -> WindowHandle<MultiWorkspace> {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/jvm-workspace"));
        fs.insert_tree(root, serde_json::json!({})).await;
        let project = Project::test(fs, [root], cx).await;
        let window = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(window.into(), ShowJvmIntelligence);
        window
    }

    fn with_item(
        workspace: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
        apply: impl FnOnce(&mut JvmWorkspace, &mut Window, &mut Context<JvmWorkspace>),
    ) {
        workspace
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace().read(cx);
                assert_eq!(workspace.items_of_type::<JvmWorkspace>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<JvmWorkspace>(cx)
                    .expect("JVM item");
                item.update(cx, |this, cx| apply(this, window, cx));
            })
            .expect("workspace update");
    }

    fn run(
        workspace: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
        command: Drive,
    ) -> Snapshot {
        workspace
            .update(cx, |multi, window, cx| {
                multi.workspace().update(cx, |workspace, cx| {
                    drive(workspace, command, window, cx).expect("JVM command");
                });
            })
            .expect("workspace update");
        cx.run_until_parked();
        workspace
            .read_with(cx, |multi, cx| {
                ready(multi.workspace().read(cx), cx)
                    .expect("JVM snapshot")
                    .expect("idle")
            })
            .expect("workspace read")
    }

    #[gpui::test]
    async fn runtime_discovery_and_attachment_each_prompt_and_cancel(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        cx.dispatch_action(workspace.into(), ShowJvmIntelligence);
        let state = run(workspace, cx, Drive::Runtime);
        assert!(state.report.is_none() && state.error.is_none());
        assert!(!cx.has_pending_prompt());
        with_item(workspace, cx, |this, window, cx| {
            assert!(this.processes.is_none() && this.pending.is_none());
            this.confirm(false, window, cx);
            assert!(this.pending.is_none());
        });
        for discover in [true, true, false, false] {
            with_item(workspace, cx, |this, window, cx| {
                if !discover {
                    this.processes = Some(Arc::new(vec![JvmTarget::synthetic(42)]));
                    this.select_process(0, window, cx);
                }
                this.confirm(discover, window, cx);
                assert!(
                    this.pending
                        .as_ref()
                        .is_some_and(|job| job.operation == Operation::Authorize)
                );
            });
            let (_, description) = cx.pending_prompt().expect("explicit consent");
            if !discover {
                assert!(description.contains("PID 42") && description.contains("jcmd"));
            }
            cx.simulate_prompt_answer(ui::t("Cancel"));
            cx.run_until_parked();
            with_item(workspace, cx, |this, _, _| {
                assert!(this.pending.is_none() && this.error.is_none());
                assert!(this.secondary.is_none());
                assert_eq!(this.processes.is_none(), discover);
            });
        }
    }

    #[gpui::test]
    async fn stale_permissions_never_rebind_to_a_reused_pid(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        run(workspace, cx, Drive::Runtime);
        with_item(workspace, cx, |this, window, cx| {
            let list = Arc::new(vec![JvmTarget::synthetic(42)]);
            this.processes = Some(Arc::new(vec![JvmTarget::synthetic(42)]));
            this.select_process(0, window, cx);
            this.authorized(Permission::Collect { list, index: 0 }, window, cx);
            assert!(this.pending.is_none());
            assert_eq!(
                this.error.as_deref(),
                Some(ui::t("The selected JVM changed. Confirm again."))
            );
            this.confirm(false, window, cx);
            this.deactivated(window, cx);
            assert!(this.processes.is_none() && this.target.is_none() && this.pending.is_none());
        });
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, _| {
            assert!(this.secondary.is_none() && this.error.is_none());
        });
    }

    #[gpui::test]
    async fn file_picker_cancellation_keeps_the_last_view(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        run(workspace, cx, Drive::Synthetic(12));
        with_item(workspace, cx, |this, window, cx| this.choose(window, cx));
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            None
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, _| {
            assert!(this.pending.is_none() && this.error.is_none());
            assert_eq!(this.matches.len(), 12);
        });
    }

    #[gpui::test(iterations = 3)]
    async fn cancellation_stops_the_reader_and_keeps_current_errors(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        let token = Arc::<AtomicBool>::default();
        with_item(workspace, cx, |this, window, cx| {
            this.start(
                Operation::Inspect,
                token.clone(),
                async { Ok(Outcome::Report(Report::synthetic(100))) },
                window,
                cx,
            );
            this.cancel(cx);
        });
        cx.run_until_parked();
        assert!(token.load(Ordering::Acquire));
        with_item(workspace, cx, |this, window, cx| {
            assert!(this.file_report.is_none() && this.pending.is_none());
            let token = Arc::<AtomicBool>::default();
            this.start(
                Operation::Inspect,
                token.clone(),
                async move {
                    token.store(true, Ordering::Release);
                    anyhow::bail!("truncated input")
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, _| {
            assert_eq!(this.error.as_deref(), Some("truncated input"));
            assert!(this.pending.is_none());
        });
    }

    #[gpui::test]
    async fn changed_files_and_rejected_paths_clear_the_previous_report(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        run(workspace, cx, Drive::Synthetic(12));
        with_item(workspace, cx, |this, _, cx| {
            let path = PathBuf::from(util::path!("/jvm-workspace/Example.class"));
            let input = this
                .project
                .read(cx)
                .find_project_path(&path, cx)
                .expect("fixture");
            this.file = Some(Input::File(path));
            this.project.update(cx, |_, cx| {
                cx.emit(Event::WorktreeUpdatedEntries(
                    input.worktree_id,
                    vec![(
                        input.path,
                        project::ProjectEntryId::MIN,
                        PathChange::Updated,
                    )]
                    .into(),
                ));
            });
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, _| {
            assert!(this.file.is_none() && this.report().is_none());
            assert!(this.matches.is_empty() && this.error.is_some());
        });
        run(workspace, cx, Drive::Synthetic(12));
        let denied = run(
            workspace,
            cx,
            Drive::Open(PathBuf::from(util::path!("/outside/Example.class"))),
        );
        assert!(denied.error.is_some() && denied.report.is_none() && denied.visible.is_empty());
    }

    #[gpui::test]
    async fn search_uses_original_row_ids_and_discards_superseded_results(cx: &mut TestAppContext) {
        let workspace = workspace(cx).await;
        let initial = run(workspace, cx, Drive::Synthetic(50_000));
        assert_eq!(initial.matches, 50_000);
        cx.simulate_keystrokes(workspace.into(), "end");
        with_item(workspace, cx, |this, _, cx| {
            assert_eq!(this.selected_id(), Some(49_999));
            this.query = "instruction 41".to_owned();
            this.filter(None, cx);
        });
        let filtered = run(workspace, cx, Drive::Search("INSTRUCTION 49999".into()));
        assert_eq!(filtered.visible, vec![49_999]);
        assert_eq!(filtered.selected, Some(49_999));
        let empty = run(workspace, cx, Drive::Search("missing".into()));
        assert_eq!(empty.matches, 0);
        assert_eq!(empty.selected, None);
        let reset = run(workspace, cx, Drive::Section(0));
        assert_eq!(reset.matches, 50_000);
        assert_eq!(run(workspace, cx, Drive::Select(42)).selected, Some(42));
    }

    #[gpui::test]
    async fn source_mapping_requires_an_exact_instruction_and_resets_on_invalidation(
        cx: &mut TestAppContext,
    ) {
        let workspace = workspace(cx).await;
        let path = PathBuf::from(util::path!("/jvm-workspace/Example.java"));
        with_item(workspace, cx, |this, _, cx| {
            let mut report = Report::synthetic(10);
            let data = Arc::get_mut(&mut report).expect("private test report");
            data.source = Some(path.clone());
            data.sections
                .insert(0, Section::new("Class", vec![Row::new("version", "61")]));
            this.file = Some(Input::Source {
                path: path.clone(),
                position: text::PointUtf16::new(5, 0),
            });
            this.file_report = Some(report);
            this.show_report(cx);
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, cx| {
            assert_eq!(this.section, 1);
            assert_eq!(this.selected_id(), Some(5));
            assert_eq!(this.source(), Some((path.as_path(), 6)));
            this.file = Some(Input::Source {
                path: path.clone(),
                position: text::PointUtf16::new(19, 0),
            });
            this.show_report(cx);
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, window, cx| {
            assert_eq!(this.section, 0);
            assert!(this.source().is_none());
            this.invalidate(window, cx);
            assert!(this.file.is_none() && this.report().is_none());
            assert!(this.matches.is_empty() && this.pending.is_none());
        });
    }

    #[gpui::test]
    async fn editing_arguments_discards_old_checks_without_replacing_the_file(
        cx: &mut TestAppContext,
    ) {
        let workspace = workspace(cx).await;
        run(workspace, cx, Drive::Synthetic(12));
        let options = run(
            workspace,
            cx,
            Drive::Check(17, "-Xms256m -Xmx1g".to_owned()),
        );
        assert_eq!(options.report.expect("option report").kind, Kind::Options);
        with_item(workspace, cx, |this, window, cx| {
            this.options
                .read(cx)
                .editor()
                .clone()
                .set_text("-Xmx2g", window, cx);
        });
        cx.run_until_parked();
        with_item(workspace, cx, |this, _, _| assert!(this.report().is_none()));
        let file = run(workspace, cx, Drive::Files);
        assert_eq!(file.matches, 12);
    }
}
