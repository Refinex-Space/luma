use crate::{
    diff_header::{self, NextDiffFile, OpenDiffSource, PreviousDiffFile},
    git_panel::GitStatusEntry,
    git_panel_settings::GitPanelSettings,
    staged_diff::StagedDiffHunkRenderer,
    unstaged_diff::UnstagedDiffHunkRenderer,
};
use anyhow::{Context as _, Result};
use buffer_diff::{BufferDiff, BufferDiffEvent, DiffHunkSecondaryStatus, WhitespacePolicy};
use editor::{
    DefaultDiffHunkRenderer, DiffHunkRenderer, Direction, Editor, EditorEvent, EditorSettings,
    HiddenDiffHunkRenderer, SelectionEffects, SplittableEditor, ToggleSplitDiff,
    actions::{GoToHunk, GoToPreviousHunk},
    file_status_label_color,
    scroll::Autoscroll,
};
use git::{
    Commit, Restore, StageAndNext, ToggleStaged, UnstageAndNext,
    repository::RepoPath,
    status::{FileStatus, StatusCode},
};
use gpui::{
    Action, App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, FocusHandle, Focusable,
    HighlightStyle, IntoElement, Render, Subscription, Task, WeakEntity, Window,
};
use language::{
    Anchor, Buffer, BufferEvent, Capability, HighlightedText, OffsetRangeExt as _, Point,
};
use multi_buffer::{MultiBuffer, PathKey, excerpt_context_lines};
use project::{
    Project, ProjectPath,
    git_store::{
        Repository, RepositoryEvent, RepositoryId,
        diff_buffer_list::{DiffBase, LoadedDiffBuffer},
    },
};
use settings::{Settings, SettingsStore, StatusStyle};
use std::{
    any::{Any, TypeId},
    cell::OnceCell,
    ops::Range,
    sync::Arc,
};
use ui::{ContextMenu, ContextMenuEntry, Divider, PopoverMenu, Tooltip, prelude::*};
use util::{
    ResultExt as _,
    paths::{PathExt as _, PathStyle},
};
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemLocation, Workspace,
    item::{ItemEvent, SaveOptions},
    notifications::{NotifyResultExt, NotifyTaskExt},
    searchable::SearchableItemHandle,
};

/// Keeps track of a task that loads the [`LoadedDiffBuffer`] for a given
/// [`DiffBase`].
///
/// Makes it possible to determine whether the task should be cancelled, in case
/// the user picks a different [`DiffBase`] while loading wasn't yet finished.
struct LoadDiffTask {
    diff_base: DiffBase,
    _task: Task<()>,
}

#[derive(Default)]
struct FileNavigation {
    previous: Option<GitStatusEntry>,
    next: Option<GitStatusEntry>,
    index: usize,
    count: usize,
}

#[derive(Default)]
struct WhitespaceComparison {
    policy: WhitespacePolicy,
    preview: Option<(Entity<Buffer>, Entity<BufferDiff>)>,
    pending: Option<Task<()>>,
    generation: u64,
    subscriptions: Vec<Subscription>,
}

pub struct SoloDiffView {
    repository: Entity<Repository>,
    repository_id: RepositoryId,
    repo_path: RepoPath,
    diff_base: DiffBase,
    loaded_diff_buffer: LoadedDiffBuffer,
    whitespace: WhitespaceComparison,
    editor: Entity<SplittableEditor>,
    workspace: WeakEntity<Workspace>,
    showing_full_file: bool,
    editing_locked: bool,
    binary: bool,
    navigation: OnceCell<FileNavigation>,
    navigation_task: Option<Task<()>>,
    load_diff_base_task: Option<LoadDiffTask>,
    _settings_subscription: Subscription,
}

impl SoloDiffView {
    pub fn open_or_focus(
        entry: GitStatusEntry,
        repository: Entity<Repository>,
        diff_base: DiffBase,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        Self::open(
            entry, repository, diff_base, workspace, false, None, window, cx,
        )
    }

    pub(crate) fn open_preview(
        entry: GitStatusEntry,
        repository: Entity<Repository>,
        diff_base: DiffBase,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        Self::open(
            entry, repository, diff_base, workspace, true, None, window, cx,
        )
    }

    fn open(
        entry: GitStatusEntry,
        repository: Entity<Repository>,
        diff_base: DiffBase,
        workspace: WeakEntity<Workspace>,
        preview: bool,
        whitespace: Option<WhitespacePolicy>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let Some(workspace) = workspace.upgrade() else {
            return Task::ready(Err(anyhow::anyhow!("workspace was dropped")));
        };

        let existing = Self::find_existing(
            workspace.read(cx),
            &repository,
            &entry.repo_path,
            &diff_base,
            cx,
        );

        if let Some(existing) = existing {
            if let Some(policy) = whitespace {
                existing.update(cx, |view, cx| {
                    view.set_whitespace_policy(policy, window, cx)
                });
            }
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&existing, true, true, window, cx);
            });
            return Task::ready(Ok(existing));
        }

        let Some(project_path) = repository
            .read(cx)
            .repo_path_to_project_path(&entry.repo_path, cx)
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "could not resolve repository path {:?}",
                entry.repo_path
            )));
        };

        let project = workspace.read(cx).project().clone();
        let repo_path = entry.repo_path;
        window.spawn(cx, async move |cx| {
            let loaded = async {
                let buffer = project
                    .update(cx, |project, cx| {
                        project.open_buffer(project_path.clone(), cx)
                    })
                    .await?;
                Self::buffer_diff_for_diff_base(&project, buffer, &diff_base, cx).await
            }
            .await;

            workspace.update_in(cx, |workspace, window, cx| {
                anyhow::ensure!(
                    Self::owns_path(&repository, &repo_path, &project_path, cx),
                    ui::t("Repository closed")
                );
                if let Some(existing) =
                    Self::find_existing(workspace, &repository, &repo_path, &diff_base, cx)
                {
                    if let Some(policy) = whitespace {
                        existing.update(cx, |view, cx| {
                            view.set_whitespace_policy(policy, window, cx)
                        });
                    }
                    workspace.activate_item(&existing, true, true, window, cx);
                    return Ok(existing);
                }
                let (loaded_diff_buffer, binary) = match loaded {
                    Ok(buffer) => (buffer, false),
                    Err(error)
                        if error.chain().any(|cause| {
                            let message = cause.to_string();
                            message.contains("Binary files are not supported")
                                || message.contains("Binary files cannot be decoded into text")
                        }) =>
                    {
                        // Both the worktree and the selected Git revision can be binary.
                        // Keep navigation available without creating an editable file.
                        let placeholder = cx.new(|cx| {
                            let mut buffer = Buffer::local("", cx);
                            buffer.set_capability(language::Capability::ReadOnly, cx);
                            buffer
                        });
                        let diff = cx.new(|cx| {
                            buffer_diff::BufferDiff::new_unchanged(
                                &placeholder.read(cx).text_snapshot(),
                                None,
                                None,
                                cx,
                            )
                        });
                        (
                            LoadedDiffBuffer {
                                main_buffer: placeholder.clone(),
                                display_buffer: placeholder,
                                diff,
                                conflict_set: None,
                            },
                            true,
                        )
                    }
                    Err(error) => return Err(error),
                };
                let workspace_handle = cx.entity();
                let view = cx.new(|cx| {
                    Self::new(
                        project,
                        repository,
                        repo_path,
                        diff_base,
                        loaded_diff_buffer,
                        binary,
                        workspace_handle,
                        window,
                        cx,
                    )
                });

                // Activating the next tab deactivates the current one and cancels
                // its pending navigation task. Configure the new view first.
                if let Some(policy) = whitespace {
                    view.update(cx, |view, cx| {
                        view.set_whitespace_policy(policy, window, cx)
                    });
                }
                let index =
                    if preview && workspace::item::PreviewTabsSettings::get_global(cx).enabled {
                        workspace.active_pane().update(cx, |pane, cx| {
                            if pane.preview_item().is_some_and(|item| item.is_dirty(cx)) {
                                return None;
                            }
                            pane.replace_preview_item_id(view.entity_id(), window, cx)
                        })
                    } else {
                        None
                    };
                workspace.add_item_to_active_pane(Box::new(view.clone()), index, true, window, cx);

                Ok(view)
            })?
        })
    }

    async fn buffer_diff_for_diff_base(
        project: &Entity<Project>,
        worktree_buffer: Entity<Buffer>,
        diff_base: &DiffBase,
        cx: &mut AsyncApp,
    ) -> Result<LoadedDiffBuffer> {
        let (display_buffer, diff) = match diff_base {
            DiffBase::Head | DiffBase::Merge { .. } => {
                let diff = project
                    .update(cx, |project, cx| {
                        project.open_uncommitted_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (worktree_buffer.clone(), diff)
            }
            DiffBase::Index => {
                let diff = project
                    .update(cx, |project, cx| {
                        project.open_unstaged_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (worktree_buffer.clone(), diff)
            }
            DiffBase::Staged => {
                let (diff, index_buffer) = project
                    .update(cx, |project, cx| {
                        project.open_staged_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (index_buffer, diff)
            }
        };
        Ok(LoadedDiffBuffer {
            display_buffer,
            main_buffer: worktree_buffer,
            diff,
            conflict_set: None,
        })
    }

    fn diff_hunk_renderer_for_diff_base(diff_base: &DiffBase) -> Arc<dyn DiffHunkRenderer> {
        match diff_base {
            DiffBase::Head | DiffBase::Merge { .. } => Arc::new(DefaultDiffHunkRenderer),
            DiffBase::Index => Arc::new(UnstagedDiffHunkRenderer),
            DiffBase::Staged => Arc::new(StagedDiffHunkRenderer),
        }
    }

    fn new(
        project: Entity<Project>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        diff_base: DiffBase,
        loaded_diff_buffer: LoadedDiffBuffer,
        binary: bool,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository_id = repository.read(cx).id;
        let showing_full_file = EditorSettings::get_global(cx).file_diff.show_full_file;
        let multibuffer = cx.new(|cx| {
            Self::build_multibuffer(
                loaded_diff_buffer.main_buffer.clone(),
                loaded_diff_buffer.display_buffer.clone(),
                loaded_diff_buffer.diff.clone(),
                showing_full_file,
                cx,
            )
        });
        let is_read_only = binary || diff_base == DiffBase::Staged;
        let renderer = Self::diff_hunk_renderer_for_diff_base(&diff_base);
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer,
                project.clone(),
                workspace.clone(),
                window,
                cx,
            )
            .with_git_comparison();
            editor.set_diff_hunk_renderer(Some(renderer), cx);
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_read_only(is_read_only);
                editor.set_should_serialize(false, cx);
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
                let snapshot = editor.snapshot(window, cx);
                editor.go_to_hunk_before_or_after_position(
                    &snapshot,
                    language::Point::new(0, 0),
                    Direction::Next,
                    true,
                    window,
                    cx,
                );
            });
            editor
        });

        let mut previous_diff_view_style = EditorSettings::get_global(cx).diff_view_style;
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                this.navigation.take();
                cx.notify();
                let diff_view_style = EditorSettings::get_global(cx).diff_view_style;
                if diff_view_style != previous_diff_view_style {
                    this.editor.update(cx, |editor, cx| {
                        if editor.diff_view_style() != diff_view_style {
                            editor.toggle_split(&ToggleSplitDiff, window, cx);
                        }
                    });
                    previous_diff_view_style = diff_view_style;
                    cx.notify();
                }
            });

        cx.subscribe(&repository, |view, _, event, cx| {
            if matches!(
                event,
                RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged
            ) {
                view.navigation.take();
                cx.notify();
            }
        })
        .detach();
        cx.observe(&editor, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            cx.emit(event.clone());
            if matches!(
                event,
                EditorEvent::SelectionsChanged { .. } | EditorEvent::BufferEdited
            ) {
                cx.notify();
            }
        })
        .detach();

        Self {
            repository,
            repository_id,
            repo_path,
            diff_base,
            loaded_diff_buffer,
            whitespace: WhitespaceComparison::default(),
            editor,
            workspace: workspace.downgrade(),
            showing_full_file,
            editing_locked: false,
            binary,
            navigation: OnceCell::new(),
            navigation_task: None,
            load_diff_base_task: None,
            _settings_subscription: settings_subscription,
        }
    }

    fn build_multibuffer(
        worktree_buffer: Entity<Buffer>,
        display_buffer: Entity<Buffer>,
        diff: Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        cx: &mut Context<MultiBuffer>,
    ) -> MultiBuffer {
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, showing_full_file, cx);

        // The capability comes from the worktree buffer rather than the display
        // buffer, so that a view opened on the read-only index buffer can become
        // editable when switched to another diff base.
        // If the worktree buffer's capability changes while the staged diff is
        // shown, the multibuffer does not pick that up, since that buffer is
        // not one of its excerpts at the time. Known limitation but feels
        // unlikely to be hit.
        let mut multibuffer = MultiBuffer::without_headers(worktree_buffer.read(cx).capability());
        multibuffer.set_excerpts_for_buffer(display_buffer, ranges, context_line_count, cx);
        multibuffer.add_diff(diff, cx);
        multibuffer
    }

    fn excerpt_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        cx: &App,
    ) -> (Vec<Range<Point>>, u32) {
        if !showing_full_file {
            let ranges = Self::hunk_ranges(buffer, diff, cx);
            if !ranges.is_empty() {
                return (ranges, excerpt_context_lines(cx));
            }
        }
        (vec![Point::zero()..buffer.read(cx).max_point()], 0)
    }

    fn hunk_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        cx: &App,
    ) -> Vec<Range<Point>> {
        let buffer = buffer.read(cx);
        diff.read(cx)
            .snapshot(cx)
            .hunks_intersecting_range(
                Anchor::min_for_buffer(buffer.remote_id())
                    ..Anchor::max_for_buffer(buffer.remote_id()),
                buffer,
            )
            .map(|diff_hunk| diff_hunk.buffer_range.to_point(buffer))
            .collect()
    }

    fn displayed_comparison(&self) -> (Entity<Buffer>, Entity<BufferDiff>) {
        self.whitespace.preview.clone().unwrap_or_else(|| {
            (
                self.loaded_diff_buffer.display_buffer.clone(),
                self.loaded_diff_buffer.diff.clone(),
            )
        })
    }

    fn set_whitespace_policy(
        &mut self,
        policy: WhitespacePolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.binary || self.whitespace.policy == policy {
            return;
        }
        self.whitespace.policy = policy;
        self.observe_comparison_source(window, cx);
        self.refresh_comparison(window, cx);
    }

    fn observe_comparison_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.whitespace.subscriptions.clear();
        if self.whitespace.policy == WhitespacePolicy::Exact {
            return;
        }
        // A preview lives outside the project's diff store. Follow both the current
        // buffer (including unsaved edits) and changes to its HEAD/index base.
        self.whitespace.subscriptions.push(cx.subscribe_in(
            &self.loaded_diff_buffer.display_buffer,
            window,
            |view, _, event: &BufferEvent, window, cx| match event {
                BufferEvent::Edited { .. }
                | BufferEvent::Reloaded
                | BufferEvent::LanguageChanged(_) => {
                    view.refresh_comparison(window, cx);
                }
                BufferEvent::DirtyChanged => {
                    cx.emit(EditorEvent::DirtyChanged);
                    cx.notify();
                }
                _ => {}
            },
        ));
        self.whitespace.subscriptions.push(cx.subscribe_in(
            &self.loaded_diff_buffer.diff,
            window,
            |view, _, event: &BufferDiffEvent, window, cx| {
                if matches!(event, BufferDiffEvent::BaseTextChanged) {
                    view.refresh_comparison(window, cx);
                }
            },
        ));
    }

    fn refresh_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.whitespace.generation += 1;
        self.whitespace.pending = None;
        self.whitespace.preview = None;
        let generation = self.whitespace.generation;
        let policy = self.whitespace.policy;
        let read_only = self.editing_locked
            || self.diff_base == DiffBase::Staged
            || policy != WhitespacePolicy::Exact;
        self.editor.update(cx, |split, cx| {
            let primary = split.rhs_editor().read(cx);
            let path = primary
                .buffer()
                .read(cx)
                .snapshot(cx)
                .buffers_with_paths()
                .next()
                .map(|(_, key)| key.clone());
            if let Some(path) = path {
                split.remove_excerpts_for_path(path, cx);
            }
            let renderer = if policy == WhitespacePolicy::Exact {
                Self::diff_hunk_renderer_for_diff_base(&self.diff_base)
            } else {
                Arc::new(HiddenDiffHunkRenderer)
            };
            split.set_diff_hunk_renderer(Some(renderer), cx);
            split.rhs_editor().update(cx, |editor, cx| {
                editor.set_read_only(read_only);
                cx.notify();
            });
        });

        if policy == WhitespacePolicy::Exact {
            self.install_comparison(window, cx);
            return;
        }

        // Neither side has a project file or a stage/restore handler. Even a stale
        // keyboard or gutter action cannot treat normalized hunks as Git edits.
        let source = self.loaded_diff_buffer.display_buffer.read(cx);
        let text = source.as_rope().clone();
        let line_ending = source.line_ending();
        let language = source.language().cloned();
        let registry = source.language_registry();
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local_normalized(text, line_ending, cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            if let Some(registry) = registry {
                buffer.set_language_registry(registry);
            }
            buffer.set_language_async(language, cx);
            buffer
        });
        let source_diff = self.loaded_diff_buffer.diff.read(cx).snapshot(cx);
        let base = source_diff
            .base_text_exists()
            .then(|| source_diff.base_text().as_rope().clone());
        let diff = BufferDiff::new_read_only_comparison(&buffer, base, policy, cx);
        self.whitespace.pending = Some(cx.spawn_in(window, async move |view, cx| {
            let diff = diff.await;
            view.update_in(cx, |view, window, cx| {
                if generation != view.whitespace.generation {
                    return;
                }
                view.whitespace.pending = None;
                view.whitespace.preview = Some((buffer, diff));
                view.install_comparison(window, cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    fn install_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (buffer, diff) = self.displayed_comparison();
        let (ranges, lines) = Self::excerpt_ranges(&buffer, &diff, self.showing_full_file, cx);
        self.editor.update(cx, |split, cx| {
            split.update_excerpts_for_path(
                PathKey::for_buffer(&buffer, cx),
                buffer,
                ranges,
                lines,
                diff,
                cx,
            );
            split.rhs_editor().update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let first = snapshot
                    .diff_hunks()
                    .next()
                    .map(|hunk| Point::new(hunk.row_range.start.0, 0))
                    .unwrap_or_else(Point::zero);
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()).nav_history(false),
                    window,
                    cx,
                    |selections| selections.select_ranges([first..first]),
                );
            });
        });
        cx.notify();
    }

    fn set_showing_full_file(
        &mut self,
        showing_full_file: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.showing_full_file == showing_full_file || self.whitespace.pending.is_some() {
            return;
        }

        let (display_buffer, diff) = self.displayed_comparison();
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, showing_full_file, cx);

        self.editor.update(cx, |editor, cx| {
            let primary = editor.rhs_editor().read(cx);
            let cursor = primary.selections.newest_anchor().head();
            let snapshot = primary.buffer().read(cx).snapshot(cx);
            let point = snapshot
                .anchor_to_buffer_anchor(cursor)
                .map(|(anchor, buffer)| language::ToPoint::to_point(&anchor, buffer));
            let path = PathKey::for_buffer(&display_buffer, cx);
            editor.remove_excerpts_for_path(path.clone(), cx);
            editor.update_excerpts_for_path(
                path,
                display_buffer.clone(),
                ranges,
                context_line_count,
                diff,
                cx,
            );
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
                if let Some(point) = point
                    && let Some(anchor) =
                        editor
                            .buffer()
                            .read(cx)
                            .buffer_point_to_anchor(&display_buffer, point, cx)
                {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| selections.select_ranges([anchor..anchor]),
                    );
                }
            });
        });

        self.showing_full_file = showing_full_file;
        cx.notify();
    }

    fn matches(
        &self,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        diff_base: &DiffBase,
        cx: &App,
    ) -> bool {
        self.repository_id == repository.read(cx).id
            && &self.repo_path == repo_path
            && &self.diff_base == diff_base
    }

    pub fn diff_base_for_repo_path(
        &self,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        cx: &App,
    ) -> Option<DiffBase> {
        if self.repository_id == repository.read(cx).id && &self.repo_path == repo_path {
            Some(self.diff_base.clone())
        } else {
            None
        }
    }

    /// Returns the project path of the buffer's file, if it has one. Unlike
    /// `Buffer::file` + `File::as_local`, this also works for remote files.
    fn buffer_project_path(buffer: &Entity<Buffer>, cx: &App) -> Option<ProjectPath> {
        buffer.read(cx).file().map(|file| ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: file.path().clone(),
        })
    }

    fn owns_path(
        repository: &Entity<Repository>,
        path: &RepoPath,
        project_path: &ProjectPath,
        cx: &App,
    ) -> bool {
        repository
            .read(cx)
            .git_store()
            .and_then(|store| {
                store
                    .read(cx)
                    .repository_and_path_for_project_path(project_path, cx)
            })
            .is_some_and(|(owner, mapped)| owner == *repository && mapped == *path)
    }

    fn file_navigation(&self, cx: &App) -> &FileNavigation {
        self.navigation.get_or_init(|| {
            let repo = self.repository.read(cx);
            // Keep the current file as an anchor after staging its last hunk.
            // The next action must still move to the next path in the same comparison.
            let mut navigation = FileNavigation {
                count: 1,
                ..Default::default()
            };
            let key_for = |path: &RepoPath, status| {
                crate::diff_multibuffer::project_diff_path_key(repo, path, status, cx)
            };
            let current = key_for(
                &self.repo_path,
                repo.status_for_path(&self.repo_path)
                    .map(|entry| entry.status)
                    .unwrap_or(FileStatus::Ignored),
            );
            let mut previous_key = None;
            let mut next_key = None;
            for entry in repo.cached_status() {
                if entry.repo_path == self.repo_path || !entry.status.has_changes() {
                    continue;
                }
                let staging = entry.status.staging();
                if !match self.diff_base {
                    DiffBase::Head => true,
                    DiffBase::Staged => staging.has_staged(),
                    DiffBase::Index => staging.has_unstaged(),
                    DiffBase::Merge { .. } => false,
                } {
                    continue;
                }
                let Some(path) = repo.repo_path_to_project_path(&entry.repo_path, cx) else {
                    continue;
                };
                if !Self::owns_path(&self.repository, &entry.repo_path, &path, cx) {
                    continue;
                }
                navigation.count += 1;
                let key = key_for(&entry.repo_path, entry.status);
                let slot = if key < current {
                    navigation.index += 1;
                    if previous_key
                        .as_ref()
                        .is_some_and(|previous| previous >= &key)
                    {
                        continue;
                    }
                    previous_key = Some(key);
                    &mut navigation.previous
                } else {
                    if next_key.as_ref().is_some_and(|next| next <= &key) {
                        continue;
                    }
                    next_key = Some(key);
                    &mut navigation.next
                };
                *slot = Some(GitStatusEntry {
                    repo_path: entry.repo_path,
                    status: entry.status,
                    staging,
                    diff_stat: entry.diff_stat,
                });
            }
            navigation
        })
    }

    fn navigate_file(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_diff_base_task.is_some() {
            return;
        }
        let navigation = self.file_navigation(cx);
        let entry = match direction {
            Direction::Prev => navigation.previous.clone(),
            Direction::Next => navigation.next.clone(),
        };
        let Some(entry) = entry else {
            return;
        };
        let repository = self.repository.clone();
        let base = self.diff_base.clone();
        let whitespace = self.whitespace.policy;
        let workspace = self.workspace.clone();
        self.navigation_task = Some(cx.spawn_in(window, async move |view, cx| {
            // Opening a diff searches the pane for existing views, including this one.
            // Wait until the action has released the current view before doing so.
            let result = async {
                let open = cx.update(|window, cx| {
                    let workspace = workspace.upgrade()?;
                    if workspace.read(cx).active_item(cx)?.item_id() != view.entity_id() {
                        return None;
                    }
                    let preview = workspace
                        .read(cx)
                        .active_pane()
                        .read(cx)
                        .is_active_preview_item(view.entity_id());
                    Some(Self::open(
                        entry,
                        repository,
                        base,
                        workspace.downgrade(),
                        preview,
                        Some(whitespace),
                        window,
                        cx,
                    ))
                })?;
                if let Some(open) = open {
                    open.await?;
                }
                anyhow::Ok(())
            }
            .await;
            result.notify_workspace_async_err(workspace, cx);
        }));
    }

    fn source_path(&self, cx: &App) -> Option<ProjectPath> {
        let main = &self.loaded_diff_buffer.main_buffer;
        if !main.read(cx).file()?.disk_state().exists() {
            return None;
        }
        let path = Self::buffer_project_path(main, cx)?;
        Self::owns_path(&self.repository, &self.repo_path, &path, cx).then_some(path)
    }

    fn jump_to_source(&mut self, _: &OpenDiffSource, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.source_path(cx) else {
            return;
        };
        let editor = self.editor.read(cx).rhs_editor().read(cx);
        let cursor = editor.selections.newest_anchor().head();
        let point = editor
            .buffer()
            .read(cx)
            .point_to_buffer_point(cursor, cx)
            .map(|(_, point)| point);
        let workspace = self.workspace.clone();
        self.navigation_task.take();
        cx.spawn_in(window, async move |view, cx| {
            let result = async {
                let open = workspace.update_in(cx, |workspace, window, cx| {
                    let view = view.upgrade()?;
                    if view.read(cx).source_path(cx).as_ref() != Some(&path) {
                        return None;
                    }
                    Some(workspace.open_path(path, None, true, window, cx))
                })?;
                let Some(open) = open else {
                    return Ok(());
                };
                let item = open.await?;
                if let Some(point) = point
                    && let Some(editor) = item.downcast::<Editor>()
                {
                    editor.update_in(cx, |editor, window, cx| {
                        let point = editor
                            .buffer()
                            .read(cx)
                            .snapshot(cx)
                            .clip_point(point, editor::Bias::Left);
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::focused()),
                            window,
                            cx,
                            |selections| {
                                selections.select_ranges([point..point]);
                            },
                        );
                    })?;
                }
                anyhow::Ok(())
            }
            .await;
            result.notify_workspace_async_err(workspace, cx);
        })
        .detach();
    }

    fn can_write(&self, cx: &App) -> bool {
        self.whitespace.policy == WhitespacePolicy::Exact
            && !self.binary
            && !self.loaded_diff_buffer.main_buffer.read(cx).read_only()
            && self
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .project()
                .is_some_and(|project| !project.read(cx).is_read_only(cx))
    }

    fn button_states(&self, cx: &App) -> SoloDiffButtonStates {
        let editor = self.editor.read(cx).rhs_editor().read(cx);
        let multibuffer = editor.buffer().read(cx);
        let snapshot = multibuffer.snapshot(cx);
        let mut selection = true;

        let mut ranges = editor
            .selections
            .disjoint_anchor_ranges()
            .collect::<Vec<_>>();
        if !ranges.iter().any(|range| range.start != range.end) {
            selection = false;
            let anchor = editor.selections.newest_anchor().head();
            if let Some((_, excerpt_range)) = snapshot.excerpt_containing(anchor..anchor)
                && let Some(range) = snapshot
                    .anchor_in_buffer(excerpt_range.context.start)
                    .zip(snapshot.anchor_in_buffer(excerpt_range.context.end))
                    .map(|(start, end)| start..end)
            {
                ranges = vec![range];
            } else {
                ranges = Vec::new();
            }
        }

        let mut stage = false;
        let mut unstage = false;
        for hunk in editor.diff_hunks_in_ranges(&ranges, &snapshot) {
            match self.diff_base {
                DiffBase::Index => {
                    stage = true;
                }
                DiffBase::Staged => {
                    unstage = true;
                }
                DiffBase::Head | DiffBase::Merge { .. } => match hunk.status.secondary {
                    DiffHunkSecondaryStatus::HasSecondaryHunk
                    | DiffHunkSecondaryStatus::SecondaryHunkAdditionPending => {
                        stage = true;
                    }
                    DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk => {
                        stage = true;
                        unstage = true;
                    }
                    DiffHunkSecondaryStatus::NoSecondaryHunk
                    | DiffHunkSecondaryStatus::SecondaryHunkRemovalPending => {
                        unstage = true;
                    }
                },
            }
        }

        let stage_status = self
            .repository
            .read(cx)
            .status_for_path(&self.repo_path)
            .map(|entry| entry.status.staging());
        let has_unstaged = stage_status.is_some_and(|status| status.has_unstaged());
        let has_staged = stage_status.is_some_and(|status| status.has_staged());
        let (show_stage_file, file_action_enabled) = match self.diff_base {
            DiffBase::Index => (true, has_unstaged),
            DiffBase::Staged => (false, has_staged),
            DiffBase::Head | DiffBase::Merge { .. } => (has_unstaged, has_unstaged || has_staged),
        };

        let can_write = self.can_write(cx);
        SoloDiffButtonStates {
            stage: can_write && stage,
            unstage: can_write && unstage,
            // The staged view is read-only, so restoring its hunks is a no-op.
            restore: can_write && (stage || unstage) && self.diff_base != DiffBase::Staged,
            selection,
            show_stage_file,
            file_action_enabled: can_write && file_action_enabled,
        }
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        self.focus_handle(cx).focus(window, cx);
        let action = action.boxed_clone();
        cx.defer(move |cx| {
            cx.dispatch_action(action.as_ref());
        });
    }

    fn change_file_stage(&self, stage: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_write(cx) {
            return;
        }
        let repository = self.repository.clone();
        let repo_path = self.repo_path.clone();
        let workspace = self.workspace.clone();
        let task = cx.spawn(async move |_, cx| {
            repository
                .update(cx, |repository, cx| {
                    if stage {
                        repository.stage_entries(vec![repo_path], cx)
                    } else {
                        repository.unstage_entries(vec![repo_path], cx)
                    }
                })
                .await
                .with_context(|| {
                    if stage {
                        "failed to stage file"
                    } else {
                        "failed to unstage file"
                    }
                })
        });
        task.detach_and_notify_err(workspace, window, cx);
    }

    /// Attempts to find an existing [`SoloDiffView`] for the given repository
    /// path and diff base.
    fn find_existing(
        workspace: &Workspace,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        diff_base: &DiffBase,
        cx: &App,
    ) -> Option<Entity<Self>> {
        workspace
            .items_of_type::<Self>(cx)
            .find(|view| view.read(cx).matches(repository, repo_path, diff_base, cx))
    }

    /// Applies the given [`LoadedDiffBuffer`] to this view as its new
    /// [`DiffBase`], replacing its excerpts, hunk renderer and read-only state
    /// in place.
    fn set_diff_base(
        &mut self,
        diff_base: DiffBase,
        loaded_diff_buffer: LoadedDiffBuffer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.diff_base = diff_base;
        self.loaded_diff_buffer = loaded_diff_buffer;
        self.navigation.take();
        self.observe_comparison_source(window, cx);
        self.refresh_comparison(window, cx);
    }

    /// Loads the diff for the given [`DiffBase`] and, once ready, applies it to
    /// this view.
    fn load_diff_base(&mut self, diff_base: DiffBase, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let project = workspace.read(cx).project().clone();
        let buffer = self.loaded_diff_buffer.main_buffer.clone();
        let workspace = self.workspace.clone();
        let diff_base_clone = diff_base.clone();
        let task = cx.spawn_in(window, async move |solo_diff_view, cx| {
            let loaded_diff_buffer =
                Self::buffer_diff_for_diff_base(&project, buffer, &diff_base_clone, cx)
                    .await
                    .notify_workspace_async_err(workspace, cx);

            solo_diff_view
                .update_in(cx, |solo_diff_view, window, cx| {
                    // Clear the pending load on both success and failure so the
                    // same base can be retried.
                    solo_diff_view.load_diff_base_task.take();

                    if let Some(loaded_diff_buffer) = loaded_diff_buffer {
                        solo_diff_view.set_diff_base(
                            diff_base_clone,
                            loaded_diff_buffer,
                            window,
                            cx,
                        );
                    }
                })
                .log_err();
        });

        self.load_diff_base_task = Some(LoadDiffTask {
            diff_base,
            _task: task,
        })
    }

    /// Switches the [`DiffBase`] of the given [`SoloDiffView`] entity to the
    /// one provided unless there's an existing [`SoloDiffView`] for that same
    /// [`RepoPath`] and [`DiffBase`], in that case, that view will be focused
    /// instead.
    ///
    /// Does nothing if the view already has the provided [`DiffBase`].
    fn switch_diff_base(
        solo_diff_view: &Entity<Self>,
        diff_base: DiffBase,
        window: &mut Window,
        cx: &mut App,
    ) {
        if solo_diff_view.read(cx).binary {
            return;
        }
        solo_diff_view.update(cx, |view, _| view.navigation_task.take());
        // If the provided `DiffBase` is already the one being loaded, do
        // nothing, to avoid dropping the existing task and doing duplicate
        // work.
        //
        // Otherwise, ensure that the task is dropped before switching to a new
        // base, as an older task might still be in flight and, not doing so,
        // would lead to the diff base being updated to the previous task's
        // diff.
        if let Some(pending) = &solo_diff_view.read(cx).load_diff_base_task {
            if pending.diff_base == diff_base {
                return;
            }

            solo_diff_view.update(cx, |view, _| view.load_diff_base_task.take());
        }

        let view = solo_diff_view.read(cx);
        if view.diff_base == diff_base {
            return;
        }

        let repository = view.repository.clone();
        let repo_path = view.repo_path.clone();
        let whitespace = view.whitespace.policy;
        let workspace = view.workspace.clone();
        let Some(workspace) = workspace.upgrade() else {
            return;
        };

        match Self::find_existing(workspace.read(cx), &repository, &repo_path, &diff_base, cx) {
            Some(existing) => {
                existing.update(cx, |target, cx| {
                    target.set_whitespace_policy(whitespace, window, cx)
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&existing, true, true, window, cx)
                });
            }
            None => {
                solo_diff_view.update(cx, |view, cx| view.load_diff_base(diff_base, window, cx))
            }
        }
    }
}

impl EventEmitter<EditorEvent> for SoloDiffView {}

impl Focusable for SoloDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for SoloDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let file_name = self
            .loaded_diff_buffer
            .main_buffer
            .read(cx)
            .file()
            .and_then(|file| {
                Some(
                    file.full_path(cx)
                        .file_name()?
                        .to_string_lossy()
                        .to_string(),
                )
            })
            .unwrap_or_else(|| {
                self.repo_path
                    .as_ref()
                    .display(PathStyle::local())
                    .into_owned()
            });
        match self.diff_base {
            DiffBase::Index | DiffBase::Staged => {
                format!("{file_name} ({})", diff_base_label(&self.diff_base)).into()
            }
            DiffBase::Head | DiffBase::Merge { .. } => file_name.into(),
        }
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(
            self.loaded_diff_buffer
                .main_buffer
                .read(cx)
                .file()
                .map(|file| file.full_path(cx).compact().to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    self.repo_path
                        .as_ref()
                        .display(PathStyle::local())
                        .into_owned()
                })
                .into(),
        )
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Solo Diff View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation_task.take();
        self.editor.deactivated(window, cx);
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<SplittableEditor>() {
            None
        } else {
            self.editor.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            let source = &self.loaded_diff_buffer.display_buffer;
            f(source.entity_id(), source.read(cx));
        } else {
            self.editor.for_each_project_item(cx, f);
        }
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        // The index buffer's historic file is excluded from editor project paths,
        // so staged views need the worktree buffer's path instead.
        self.editor
            .read(cx)
            .active_project_path(cx)
            .or_else(|| Self::buffer_project_path(&self.loaded_diff_buffer.main_buffer, cx))
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            })
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor.update(cx, |editor, cx| {
            editor
                .rhs_editor()
                .update(cx, |editor, cx| editor.navigate(data, window, cx))
        })
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::Hidden
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<gpui::Font>)> {
        let text: SharedString = self
            .repo_path
            .as_ref()
            .display(PathStyle::local())
            .into_owned()
            .into();

        // When the git panel is set to convey status via label color rather
        // than an icon, tint the whole path like multibuffer headers do.
        let mut highlights = Vec::new();
        if GitPanelSettings::get_global(cx).status_style == StatusStyle::LabelColor
            && let Some(status) = self
                .repository
                .read(cx)
                .status_for_path(&self.repo_path)
                .map(|entry| entry.status)
        {
            highlights.push((
                0..text.len(),
                HighlightStyle::color(file_status_label_color(Some(status)).color(cx)),
            ));
        }

        Some((
            vec![HighlightedText { text, highlights }],
            Some(
                theme_settings::ThemeSettings::get_global(cx)
                    .buffer_font
                    .clone(),
            ),
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.added_to_workspace(workspace, window, cx)
            })
        });
    }

    fn is_dirty(&self, cx: &App) -> bool {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            self.loaded_diff_buffer.display_buffer.read(cx).is_dirty()
        } else {
            self.editor.read(cx).is_dirty(cx)
        }
    }

    fn has_conflict(&self, cx: &App) -> bool {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            self.loaded_diff_buffer
                .display_buffer
                .read(cx)
                .has_conflict()
        } else {
            self.editor.read(cx).has_conflict(cx)
        }
    }

    fn capability(&self, cx: &App) -> Capability {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            Capability::ReadOnly
        } else {
            self.editor.read(cx).capability(cx)
        }
    }

    fn can_save(&self, cx: &App) -> bool {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            // Keep the close-with-unsaved-changes prompt for the source editor.
            self.diff_base != DiffBase::Staged
                && !self.editing_locked
                && self.is_dirty(cx)
                && !self.loaded_diff_buffer.main_buffer.read(cx).read_only()
        } else {
            self.editor.read(cx).can_save(cx)
        }
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.whitespace.policy != WhitespacePolicy::Exact {
            if options.autosave || !self.can_save(cx) || project.read(cx).is_read_only(cx) {
                return Task::ready(Ok(()));
            }
            // Only a close/save decision may save the source, never the comparison copy.
            self.set_whitespace_policy(WhitespacePolicy::Exact, window, cx);
        }
        self.editor.save(options, project, window, cx)
    }
}

impl Render for SoloDiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.repository.read(cx).status_for_path(&self.repo_path);
        let deleted = status.is_some_and(|entry| match (&self.diff_base, entry.status) {
            (DiffBase::Staged, FileStatus::Tracked(status)) => {
                status.index_status == StatusCode::Deleted
            }
            (_, status) => status.is_deleted(),
        });
        let message = if self.binary {
            Some(ui::t("(binary file not shown)"))
        } else if deleted {
            Some(ui::t("Deleted"))
        } else if self.whitespace.pending.is_some() {
            Some(ui::t("Loading changes…"))
        } else if self
            .displayed_comparison()
            .1
            .read(cx)
            .snapshot(cx)
            .is_empty()
        {
            Some(ui::t("No text differences"))
        } else {
            None
        };
        v_flex()
            .size_full()
            .key_context("SoloGitDiff")
            .when(self.whitespace.policy != WhitespacePolicy::Exact, |view| {
                view.capture_action(|_: &ToggleStaged, _, cx| cx.stop_propagation())
                    .capture_action(|_: &StageAndNext, _, cx| cx.stop_propagation())
                    .capture_action(|_: &UnstageAndNext, _, cx| cx.stop_propagation())
                    .capture_action(|_: &Restore, _, cx| cx.stop_propagation())
                    .capture_action(|_: &git::RestoreAndNext, _, cx| cx.stop_propagation())
                    .capture_action(|_: &git::RestoreFile, _, cx| cx.stop_propagation())
                    .capture_action(|_: &git::StageFile, _, cx| cx.stop_propagation())
                    .capture_action(|_: &git::UnstageFile, _, cx| cx.stop_propagation())
            })
            .on_action(cx.listener(|view, _: &PreviousDiffFile, window, cx| {
                view.navigate_file(Direction::Prev, window, cx)
            }))
            .on_action(cx.listener(|view, _: &NextDiffFile, window, cx| {
                view.navigate_file(Direction::Next, window, cx)
            }))
            .on_action(cx.listener(Self::jump_to_source))
            .child(
                div()
                    .w_full()
                    .h_9()
                    .flex_shrink_0()
                    .child(gpui::container_query({
                        let view = cx.entity();
                        move |size, window, cx| {
                            view.update(cx, |view, cx| {
                                view.render_comparison_toolbar(size.width, window, cx)
                            })
                        }
                    })),
            )
            .child(self.render_revisions(cx))
            .when_some(message, |view, message| {
                view.child(
                    h_flex()
                        .flex_none()
                        .w_full()
                        .px_2()
                        .py_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(if deleted {
                                    Color::VersionControlDeleted
                                } else {
                                    Color::Muted
                                }),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .size_full()
                    .child(self.editor.clone()),
            )
    }
}

struct SoloDiffButtonStates {
    stage: bool,
    unstage: bool,
    restore: bool,
    selection: bool,
    /// Which button to show, "Stage All" when `true` or "Unstage All" when
    /// `false`.
    show_stage_file: bool,
    /// Whether the "Stage All" or "Unstage All" button is enabled.
    file_action_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use multi_buffer::MultiBufferRow;

    #[gpui::test]
    fn test_changes_only_multibuffer_has_one_buffer_and_expand_controls(cx: &mut TestAppContext) {
        let base_text = (0..20)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let current_text = base_text.replace("line 10", "changed line 10");
        let buffer = cx.new(|cx| Buffer::local(current_text, cx));
        let diff = cx.new(|cx| {
            buffer_diff::BufferDiff::new_with_base_text(
                &base_text,
                &buffer.read(cx).text_snapshot(),
                cx,
            )
        });
        let multibuffer =
            cx.new(|cx| SoloDiffView::build_multibuffer(buffer.clone(), buffer, diff, false, cx));

        let (is_singleton, buffer_count, has_expand_controls) =
            multibuffer.update(cx, |multibuffer, cx| {
                (
                    multibuffer.is_singleton(),
                    multibuffer.snapshot(cx).all_buffer_ids().count(),
                    multibuffer
                        .snapshot(cx)
                        .row_infos(MultiBufferRow(0))
                        .any(|row| row.expand_info.is_some()),
                )
            });

        assert!(!is_singleton);
        assert_eq!(buffer_count, 1);
        assert!(has_expand_controls);
    }

    fn init_test(cx: &mut TestAppContext) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    #[gpui::test]
    async fn test_file_navigation_respects_base_and_opens_worktree_source(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "a.rs": "staged\n",
                "b.rs": "working tree\n",
                "c.rs": "partial\n",
                "e.bin": "\0\0\0\0\0\0",
                "f.rs": "same\n"
            }),
        )
        .await;
        fs.insert_tree(
            path!("/other"),
            serde_json::json!({".git": {}, "b.rs": "other\n"}),
        )
        .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_and_index_for_repo(
            dot_git,
            &[
                ("a.rs", "original\n".into()),
                ("b.rs", "original\n".into()),
                ("c.rs", "original\n".into()),
                ("d.rs", "deleted\n".into()),
                ("f.rs", "same\n".into()),
            ],
        );
        fs.with_git_state(dot_git, true, |state| {
            state
                .index_contents
                .insert(repo_path("a.rs"), b"staged\n".to_vec());
            state
                .index_contents
                .insert(repo_path("c.rs"), b"index\n".to_vec());
        })
        .expect("staged entries");
        let project = Project::test(
            fs.clone(),
            [Path::new(path!("/project")), Path::new(path!("/other"))],
            cx,
        )
        .await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .repositories(cx)
                .values()
                .find(|repo| {
                    repo.read(cx).work_directory_abs_path.as_ref() == Path::new(path!("/project"))
                })
                .cloned()
                .expect("project repository")
        });
        let open = |path: &str, base: DiffBase, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let path = repo_path(path);
                let status = repository
                    .read(cx)
                    .status_for_path(&path)
                    .map(|entry| entry.status)
                    .unwrap_or(FileStatus::Untracked);
                let entry = GitStatusEntry {
                    repo_path: path,
                    staging: status.staging(),
                    status,
                    diff_stat: None,
                };
                SoloDiffView::open_or_focus(
                    entry,
                    repository.clone(),
                    base,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
        };
        let activate = |view: &Entity<SoloDiffView>, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.activate_window();
                view.focus_handle(cx).focus(window, cx);
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        };
        let active_view = |cx: &gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<SoloDiffView>(cx)
                    .expect("active diff")
            })
        };
        let staged = open("a.rs", DiffBase::Staged, cx)
            .await
            .expect("first staged file");
        activate(&staged, cx);
        assert!(cx.debug_bounds("git-diff-revisions").is_some());
        assert!(cx.debug_bounds("diff-file-navigation").is_some());
        staged.read_with(cx, |view, cx| {
            let files = view.file_navigation(cx);
            assert_eq!((files.index, files.count), (0, 2));
            assert!(files.previous.is_none());
        });
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        let partial = active_view(cx);
        partial.read_with(cx, |view, cx| {
            assert_eq!(view.repository, repository);
            assert_eq!(view.repo_path, repo_path("c.rs"));
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            assert!(view.file_navigation(cx).next.is_none());
        });
        activate(&partial, cx);
        cx.dispatch_action(PreviousDiffFile);
        cx.run_until_parked();
        assert_eq!(active_view(cx), staged);
        activate(&staged, cx);
        cx.dispatch_action(OpenDiffSource);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("source editor");
            assert_eq!(editor.read(cx).text(cx), "staged\n");
            assert!(!editor.read(cx).read_only(cx));
            assert!(workspace.active_item_as::<SoloDiffView>(cx).is_none());
        });

        let working = open("c.rs", DiffBase::Index, cx)
            .await
            .expect("unstaged comparison");
        working.read_with(cx, |view, cx| {
            let files = view.file_navigation(cx);
            assert_eq!((files.index, files.count), (1, 4));
            assert_eq!(
                files.previous.as_ref().map(|entry| &entry.repo_path),
                Some(&repo_path("b.rs"))
            );
            assert_eq!(
                files.next.as_ref().map(|entry| &entry.repo_path),
                Some(&repo_path("d.rs"))
            );
        });
        activate(&working, cx);
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        let deleted = active_view(cx);
        deleted.read_with(cx, |view, cx| {
            assert_eq!(view.repo_path, repo_path("d.rs"));
            assert!(view.source_path(cx).is_none());
            assert!(
                !view
                    .loaded_diff_buffer
                    .diff
                    .read(cx)
                    .snapshot(cx)
                    .is_empty()
            );
        });
        activate(&deleted, cx);
        cx.dispatch_action(OpenDiffSource);
        cx.run_until_parked();
        assert_eq!(active_view(cx), deleted);
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        let binary = active_view(cx);
        binary.read_with(cx, |view, cx| {
            assert_eq!(view.repo_path, repo_path("e.bin"));
            assert!(view.binary);
            assert!(!view.can_write(cx));
            assert!(!view.button_states(cx).file_action_enabled);
            assert!(view.source_path(cx).is_none());
        });
        activate(&binary, cx);
        cx.dispatch_action(PreviousDiffFile);
        cx.run_until_parked();
        assert_eq!(active_view(cx), deleted);
        let clean = open("f.rs", DiffBase::Head, cx)
            .await
            .expect("unchanged file");
        clean.read_with(cx, |view, cx| {
            assert!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .snapshot(cx)
                    .is_empty()
            );
            assert!(!view.binary);
            assert!(!view.button_states(cx).file_action_enabled);
        });
        fs.with_git_state(dot_git, false, |state| {
            assert_eq!(
                state
                    .index_contents
                    .get(&repo_path("c.rs"))
                    .map(Vec::as_slice),
                Some(b"index\n".as_slice())
            );
            assert!(state.commit_history.is_empty());
        })
        .expect("navigation must not change the index");
    }

    #[gpui::test]
    async fn test_git_comparison_layout_and_dirty_preview(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.minimum_split_diff_width = Some(0.);
                    settings.git_panel.get_or_insert_default().tree_view = Some(true);
                    settings.editor.diff_view_style = Some(settings::DiffViewStyle::Split);
                })
            });
        });
        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {}, "one.txt":"value = 20\nnext\n", "two.txt":"new second\n",
                "z": { "child.txt":"nested change\n" }
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("one.txt", "value = 10\nnext\n".into()),
                ("two.txt", "old second\n".into()),
                ("z/child.txt", "old nested\n".into()),
            ],
        );
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("active repository")
        });
        let open = |name: &str, cx: &mut gpui::VisualTestContext| {
            let path = repo_path(name);
            cx.update(|window, cx| {
                let status = repository
                    .read(cx)
                    .status_for_path(&path)
                    .expect("changed file")
                    .status;
                SoloDiffView::open_preview(
                    GitStatusEntry {
                        repo_path: path,
                        staging: status.staging(),
                        status,
                        diff_stat: None,
                    },
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
        };
        let first = open("one.txt", cx).await.expect("first comparison");
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.activate_window();
            first.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("git-comparison-gutter").is_some());
        assert!(cx.debug_bounds("git-file-diff-toolbar").is_some());
        first.read_with(cx, |view, cx| {
            let files = view.file_navigation(cx);
            assert_eq!((files.index, files.count), (1, 3));
            assert_eq!(
                files
                    .previous
                    .as_ref()
                    .map(|entry| entry.repo_path.as_unix_str()),
                Some("z/child.txt")
            );
            assert_eq!(
                files
                    .next
                    .as_ref()
                    .map(|entry| entry.repo_path.as_unix_str()),
                Some("two.txt")
            );
        });
        let unified = cx
            .debug_bounds("git-diff-unified")
            .expect("unified mode")
            .center();
        cx.simulate_click(unified, gpui::Modifiers::none());
        cx.run_until_parked();
        first.read_with(cx, |view, cx| assert!(!view.editor.read(cx).is_split()));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let split = cx
            .debug_bounds("git-diff-side-by-side")
            .expect("split mode")
            .center();
        cx.simulate_click(split, gpui::Modifiers::none());
        cx.run_until_parked();
        first.update(cx, |view, cx| {
            assert!(view.editor.read(cx).is_split());
            view.toggle_edit_lock(cx);
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            view.toggle_edit_lock(cx);
            assert!(!view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            view.loaded_diff_buffer
                .main_buffer
                .update(cx, |buffer, cx| buffer.edit([(0..0, "draft\n")], None, cx));
        });
        cx.run_until_parked();
        first.read_with(cx, |view, cx| assert!(view.is_dirty(cx)));
        let second = open("two.txt", cx).await.expect("second comparison");
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.active_item_as::<SoloDiffView>(cx), Some(second));
            assert!(
                workspace
                    .items_of_type::<SoloDiffView>(cx)
                    .any(|item| item == first)
            );
            assert!(
                first
                    .read(cx)
                    .loaded_diff_buffer
                    .main_buffer
                    .read(cx)
                    .text()
                    .starts_with("draft")
            );
        });
    }

    #[gpui::test]
    async fn whitespace_preview_tracks_dirty_worktree_and_index_without_writing(
        cx: &mut TestAppContext,
    ) {
        use git::repository::repo_path;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let dot_git = Path::new(path!("/project/.git"));
        let path = repo_path("a.txt");
        let head = "foo = 1\nunchanged\nentry = 12\n";
        let index = "foo=1\nunchanged\nentry = 18\n";
        let worktree = "  foo=1  \nunchanged\nentry = 20\n";
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {}, "a.txt": worktree, "b.txt": "b = 1\n"
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            dot_git,
            &[("a.txt", head.into()), ("b.txt", "b=1\n".into())],
        );
        fs.set_index_for_repo(
            dot_git,
            &[("a.txt", index.into()), ("b.txt", "b=1\n".into())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repo")
        });
        let view = cx
            .update(|window, cx| {
                let status = repository
                    .read(cx)
                    .status_for_path(&path)
                    .expect("status")
                    .status;
                SoloDiffView::open_or_focus(
                    GitStatusEntry {
                        repo_path: path.clone(),
                        status,
                        staging: status.staging(),
                        diff_stat: None,
                    },
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .expect("worktree comparison");
        cx.run_until_parked();
        let live = view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        live.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "unsaved\n")], None, cx)
        });
        cx.run_until_parked();
        let choose = |policy, cx: &mut gpui::VisualTestContext| {
            view.update_in(cx, |view, window, cx| {
                view.set_whitespace_policy(policy, window, cx)
            });
            cx.run_until_parked();
        };
        choose(WhitespacePolicy::IgnoreAll, cx);
        cx.update(|window, cx| {
            window.activate_window();
            view.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("diff-whitespace-policy").is_some());
        assert!(cx.debug_bounds("diff-filtered-preview").is_some());
        view.read_with(cx, |view, cx| {
            let (buffer, diff) = view.displayed_comparison();
            assert_ne!(buffer, live);
            assert_eq!(buffer.read(cx).text(), format!("unsaved\n{worktree}"));
            assert_eq!(diff.read(cx).base_text_string(cx).as_deref(), Some(head));
            assert!(diff.read(cx).operations().is_none());
            assert!(view.is_dirty(cx));
            assert!(!view.can_write(cx));
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            assert!(buffer.read(cx).read_only());
            assert_eq!(view.capability(cx), Capability::ReadOnly);
            let controls = view.button_states(cx);
            assert!(
                !controls.stage
                    && !controls.unstage
                    && !controls.restore
                    && !controls.file_action_enabled
            );
        });
        view.update_in(cx, |view, window, cx| {
            view.save(
                SaveOptions {
                    autosave: true,
                    format: false,
                    ..Default::default()
                },
                project.clone(),
                window,
                cx,
            )
        })
        .await
        .expect("read-only preview");
        view.read_with(cx, |view, _| {
            assert_eq!(view.whitespace.policy, WhitespacePolicy::IgnoreAll)
        });
        cx.dispatch_action(ToggleStaged);
        cx.dispatch_action(StageAndNext);
        cx.dispatch_action(Restore);
        cx.simulate_input("blocked");
        cx.run_until_parked();
        assert_eq!(
            fs.read_file_sync(path!("/project/a.txt"))
                .expect("working tree"),
            worktree.as_bytes()
        );
        fs.with_git_state(dot_git, false, |state| {
            assert_eq!(
                state.index_contents.get(&path).map(Vec::as_slice),
                Some(index.as_bytes())
            );
        })
        .expect("index");
        live.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "external\n")], None, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.displayed_comparison().0.read(cx).text(),
                format!("external\nunsaved\n{worktree}")
            );
        });
        cx.update(|window, cx| SoloDiffView::switch_diff_base(&view, DiffBase::Staged, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Staged);
            let (buffer, diff) = view.displayed_comparison();
            assert_eq!(buffer.read(cx).text(), index);
            assert_eq!(diff.read(cx).snapshot(cx).changed_row_counts(), (1, 1));
            assert!(diff.read(cx).operations().is_none());
            assert!(!view.button_states(cx).file_action_enabled);
        });
        cx.dispatch_action(UnstageAndNext);
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            assert_eq!(
                state.index_contents.get(&path).map(Vec::as_slice),
                Some(index.as_bytes())
            );
        })
        .expect("still staged");
        cx.update(|window, cx| SoloDiffView::switch_diff_base(&view, DiffBase::Index, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let (buffer, diff) = view.displayed_comparison();
            assert_eq!(diff.read(cx).base_text_string(cx).as_deref(), Some(index));
            assert_eq!(
                buffer.read(cx).text(),
                format!("external\nunsaved\n{worktree}")
            );
        });
        let updated_index = "foo=1\nunchanged\nentry = 19\n";
        fs.set_index_for_repo(
            dot_git,
            &[("a.txt", updated_index.into()), ("b.txt", "b=1\n".into())],
        );
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.displayed_comparison()
                    .1
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some(updated_index)
            );
        });
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let next = workspace
                .active_item_as::<SoloDiffView>(cx)
                .expect("next view");
            let next = next.read(cx);
            assert_eq!(next.repo_path, repo_path("b.txt"));
            assert_eq!(next.whitespace.policy, WhitespacePolicy::IgnoreAll);
            assert!(!next.can_write(cx));
            assert!(
                next.displayed_comparison()
                    .1
                    .read(cx)
                    .snapshot(cx)
                    .is_empty()
            );
        });
        cx.dispatch_action(PreviousDiffFile);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(view.clone())
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.set_whitespace_policy(WhitespacePolicy::TrimEdges, window, cx);
            view.set_whitespace_policy(WhitespacePolicy::Exact, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let (buffer, diff) = view.displayed_comparison();
            assert_eq!(buffer, live);
            assert_eq!(diff, view.loaded_diff_buffer.diff);
            assert!(!view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            assert!(view.is_dirty(cx));
            assert_eq!(
                live.read(cx).text(),
                format!("external\nunsaved\n{worktree}")
            );
        });
    }

    #[gpui::test]
    async fn test_solo_diff_view_diff_bases(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "partial.rs": "worktree one\nworktree two\nworktree three\n",
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "partial.rs",
                TrackedStatus {
                    index_status: StatusCode::Modified,
                    worktree_status: StatusCode::Modified,
                }
                .into(),
            )],
        );
        fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
            state.head_contents.insert(
                repo_path("partial.rs"),
                "head one\nhead two\nhead three\nhead four\n".into(),
            );
            state
                .index_contents
                .insert(repo_path("partial.rs"), "index one\nindex two\n".into());
        })
        .expect("fake repository should exist");

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.read(|cx| {
            project
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .as_local()
                .unwrap()
                .scan_complete()
        })
        .await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("partial.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Modified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::PartiallyStaged,
            diff_stat: None,
        };

        let workspace_handle = workspace.downgrade();
        let unstaged_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry.clone(),
                    repository.clone(),
                    DiffBase::Index,
                    workspace_handle.clone(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        unstaged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Index);
            assert_eq!(view.tab_content_text(0, cx), "partial.rs (Unstaged)");
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "worktree one\nworktree two\nworktree three\n"
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some("index one\nindex two\n")
            );
            assert!(!view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let button_states = view.button_states(cx);
            assert!(button_states.show_stage_file);
            assert!(button_states.file_action_enabled);
        });

        // Ensure that switching diff bases one right after the other ends up
        // with the latest diff base, even if the task for the first one had not
        // yet finished.
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Head, window, cx);
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        unstaged_view.read_with(cx, |view, _| assert_eq!(view.diff_base, DiffBase::Index));

        // Switching to Staged and back should reuse the existing view.
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Staged, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );

            let view = unstaged_view.read(cx);
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            let buffers = editor.buffer().read(cx).all_buffers();

            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 1);
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert_eq!(editor.read_only(cx), true);
            assert_eq!(buffers.len(), 1);
            assert!(buffers.contains(&view.loaded_diff_buffer.display_buffer));
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "index one\nindex two\n"
            );
        });

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );

            let view = unstaged_view.read(cx);
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            let buffers = editor.buffer().read(cx).all_buffers();

            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 1);
            assert_eq!(view.diff_base, DiffBase::Index);
            assert_eq!(editor.read_only(cx), false);
            assert_eq!(buffers.len(), 1);
            assert!(buffers.contains(&view.loaded_diff_buffer.display_buffer));
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "worktree one\nworktree two\nworktree three\n"
            );
        });

        let staged_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Staged,
                    workspace_handle,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        staged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert_eq!(view.tab_content_text(0, cx), "partial.rs (Staged)");
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "index one\nindex two\n"
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some("head one\nhead two\nhead three\nhead four\n")
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let button_states = view.button_states(cx);
            assert!(!button_states.restore);
            assert!(!button_states.show_stage_file);
            assert!(button_states.file_action_enabled);
        });

        let project_path = project.read_with(cx, |project, cx| {
            project
                .find_project_path(path!("/project/partial.rs"), cx)
                .expect("partial.rs should have a project path")
        });
        staged_view.read_with(cx, |view, cx| {
            assert!(view.editor.read(cx).active_project_path(cx).is_none());
            assert_eq!(view.active_project_path(cx), Some(project_path.clone()));
        });

        let buffer =
            staged_view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        buffer.update(cx, |buffer, cx| {
            let mut file = project::File::from_dyn(buffer.file())
                .expect("worktree buffer should have a project file")
                .clone();
            file.is_local = false;
            buffer.file_updated(Arc::new(file), cx);
        });

        staged_view.read_with(cx, |view, cx| {
            assert!(
                view.loaded_diff_buffer
                    .main_buffer
                    .read(cx)
                    .file()
                    .expect("file should exist")
                    .as_local()
                    .is_none()
            );
            assert_eq!(view.active_project_path(cx), Some(project_path));
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(crate::file_diff_entry(workspace, cx).is_some());
        });

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Head, window, cx);
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        staged_view.read_with(cx, |view, _| assert_eq!(view.diff_base, DiffBase::Staged));
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
        });

        workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                assert_eq!(pane.index_for_item(&unstaged_view), Some(0));
                pane.set_pinned_count(1);
                cx.notify();
            });
        });
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Head, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let view = workspace
                .active_item_as::<SoloDiffView>(cx)
                .expect("a solo diff should be active");
            assert_eq!(view.read(cx).diff_base, DiffBase::Head);
            assert_eq!(view.read(cx).tab_content_text(0, cx), "partial.rs");
            assert!(
                view.read(cx)
                    .editor
                    .read(cx)
                    .rhs_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .all_diff_hunks_expanded()
            );
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            let pane = workspace.active_pane().read(cx);
            assert_eq!(pane.index_for_item(&view), Some(0));
            assert_eq!(pane.pinned_count(), 1);
        });
    }
}

fn diff_base_label(diff_base: &DiffBase) -> &'static str {
    match diff_base {
        DiffBase::Head | DiffBase::Merge { .. } => ui::t("Uncommitted"),
        DiffBase::Index => ui::t("Unstaged"),
        DiffBase::Staged => ui::t("Staged"),
    }
}

impl SoloDiffView {
    fn render_revisions(&self, cx: &App) -> gpui::AnyElement {
        let split = self.editor.read(cx);
        let (left, mut right) = diff_header::revision_names(&self.diff_base);
        if self.diff_base != DiffBase::Staged
            && let Some(branch) = self.repository.read(cx).branch.as_ref()
        {
            right = format!("{} ({})", branch.name(), ui::t("Local")).into();
        }
        let path: SharedString = self.repo_path.as_unix_str().to_owned().into();
        let filtered = self.whitespace.policy != WhitespacePolicy::Exact;
        let after = diff_header::revision_label(
            right,
            filtered || split.rhs_editor().read(cx).read_only(cx),
            "solo-after",
        );
        let mut before = h_flex()
            .gap_2()
            .min_w_0()
            .overflow_hidden()
            .child(diff_header::revision_label(left, true, "solo-before"))
            .child(
                div()
                    .id("comparison-file")
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        Label::new(path.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_start(),
                    )
                    .tooltip(move |_, cx| Tooltip::simple(path.clone(), cx)),
            );
        let mut bar = h_flex()
            .id("git-diff-revisions")
            .debug_selector(|| "git-diff-revisions".into())
            .h_7()
            .flex_shrink_0()
            .w_full()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().editor_background);
        if let Some(ratio) = split.split_ratio(cx) {
            before = before.w(relative(ratio));
        } else {
            before = before.flex_1();
            bar = bar.child(before).child(
                Icon::new(IconName::ArrowRight)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            );
            return bar.child(after).into_any_element();
        }
        bar.child(before).child(after).into_any_element()
    }

    fn toggle_edit_lock(&mut self, cx: &mut Context<Self>) {
        if self.diff_base == DiffBase::Staged || !self.can_write(cx) {
            return;
        }
        self.editing_locked = !self.editing_locked;
        self.editor
            .read(cx)
            .rhs_editor()
            .clone()
            .update(cx, |editor, cx| {
                editor.set_read_only(self.editing_locked);
                cx.notify();
            });
        cx.notify();
    }

    fn comparison_settings(&self, cx: &Context<Self>) -> impl IntoElement {
        let target = cx.weak_entity();
        PopoverMenu::new("comparison-settings")
            .anchor(gpui::Anchor::TopRight)
            .trigger_with_tooltip(
                IconButton::new("comparison-gear", IconName::Settings)
                    .aria_label(ui::t("Comparison Settings"))
                    .icon_size(IconSize::Small),
                Tooltip::text(ui::t("Comparison Settings")),
            )
            .menu(move |window, cx| {
                let view = target.upgrade()?;
                let file = view.read(cx);
                let state = file.button_states(cx);
                let base = file.diff_base.clone();
                let binary = file.binary;
                let staging = file
                    .repository
                    .read(cx)
                    .status_for_path(&file.repo_path)
                    .map(|entry| entry.status.staging());
                let focus = file.focus_handle(cx);
                let locked = file.editing_locked;
                let writable = file.can_write(cx);
                let view = view.downgrade();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    menu = menu.context(focus).header(ui::t("Select Diff Base"));
                    for comparison in [DiffBase::Head, DiffBase::Index, DiffBase::Staged] {
                        let has_changes = staging.is_some_and(|status| match comparison {
                            DiffBase::Index => status.has_unstaged(),
                            DiffBase::Staged => status.has_staged(),
                            _ => true,
                        });
                        let view = view.clone();
                        menu = menu.toggleable_entry_disabled_when(
                            diff_base_label(&comparison),
                            base == comparison,
                            binary || (!has_changes && base != comparison),
                            IconPosition::Start,
                            None,
                            move |window, cx| {
                                if let Some(view) = view.upgrade() {
                                    SoloDiffView::switch_diff_base(
                                        &view,
                                        comparison.clone(),
                                        window,
                                        cx,
                                    );
                                }
                            },
                        );
                    }
                    let entry = |title: &'static str, action: Box<dyn Action>, enabled: bool| {
                        let view = view.clone();
                        ContextMenuEntry::new(title)
                            .disabled(!enabled)
                            .action(action.boxed_clone())
                            .handler(move |window, cx| {
                                if let Some(view) = view.upgrade() {
                                    let focus = view.focus_handle(cx);
                                    focus.focus(window, cx);
                                    focus.dispatch_action(action.as_ref(), window, cx);
                                }
                            })
                    };
                    menu = menu
                        .separator()
                        .item(entry(
                            ui::t("Toggle Soft Wrap"),
                            Box::new(editor::actions::ToggleSoftWrap),
                            !binary,
                        ))
                        .toggleable_entry_disabled_when(
                            ui::t("Lock Editing"),
                            locked || base == DiffBase::Staged || !writable,
                            !writable || base == DiffBase::Staged,
                            IconPosition::Start,
                            None,
                            {
                                let view = view.clone();
                                move |_, cx| {
                                    view.update(cx, |file, cx| file.toggle_edit_lock(cx))
                                        .log_err();
                                }
                            },
                        )
                        .item(entry(
                            ui::t("Show Project Diff"),
                            Box::new(crate::project_diff::DiffHead),
                            true,
                        ))
                        .separator();
                    if state.selection {
                        menu = menu.item(entry(
                            ui::t("Toggle Staged"),
                            Box::new(ToggleStaged),
                            state.stage || state.unstage,
                        ));
                    } else {
                        menu = menu
                            .item(entry(
                                ui::t("Stage and Go to Next Hunk"),
                                Box::new(StageAndNext),
                                state.stage,
                            ))
                            .item(entry(
                                ui::t("Unstage and Go to Next Hunk"),
                                Box::new(UnstageAndNext),
                                state.unstage,
                            ));
                    }
                    menu.item(entry(
                        ui::t("Restore Selected Hunks"),
                        Box::new(Restore),
                        state.restore && !locked,
                    ))
                    .item(
                        ContextMenuEntry::new(if state.show_stage_file {
                            ui::t("Stage File")
                        } else {
                            ui::t("Unstage File")
                        })
                        .disabled(!state.file_action_enabled)
                        .handler({
                            let view = view.clone();
                            move |window, cx| {
                                view.update(cx, |file, cx| {
                                    file.change_file_stage(state.show_stage_file, window, cx)
                                })
                                .log_err();
                            }
                        }),
                    )
                    .item(entry(ui::t("Commit"), Box::new(Commit), writable))
                }))
            })
    }

    fn render_comparison_toolbar(
        &self,
        width: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let focus = self.focus_handle(cx);
        let editor = self.editor.read(cx);
        let compact = width < window.rem_size() * 32.;
        let (current, total) = diff_header::hunk_position(editor, cx).unwrap_or_default();
        let files = self.file_navigation(cx);
        let file_buttons = diff_header::file_navigation(
            &self.editor,
            files.index,
            files.count,
            self.repo_path.as_unix_str().to_owned().into(),
            cx,
        );
        let expand_title = if self.showing_full_file {
            ui::t("Collapse Unchanged Fragments")
        } else {
            ui::t("Show Full File")
        };
        let position = if compact {
            format!("{current}/{total}")
        } else if ui::is_chinese() {
            format!("{total} 处差异")
        } else if total == 1 {
            "1 difference".to_owned()
        } else {
            format!("{total} differences")
        };
        let controls = diff_header::comparison_modes(&self.editor, cx);
        h_flex()
            .id("git-file-diff-toolbar")
            .debug_selector(|| "git-file-diff-toolbar".into())
            .w_full()
            .h_full()
            .px_1()
            .gap_0p5()
            .overflow_hidden()
            .bg(cx.theme().colors().toolbar_background)
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("diff-previous-change", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .disabled(total == 0)
                    .aria_label(ui::t("Go to Previous Hunk"))
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("Go to Previous Hunk"),
                        &GoToPreviousHunk,
                        &focus,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&GoToPreviousHunk, window, cx)
                    })),
            )
            .child(
                IconButton::new("diff-next-change", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .disabled(total == 0)
                    .aria_label(ui::t("Go to Next Hunk"))
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("Go to Next Hunk"),
                        &GoToHunk,
                        &focus,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&GoToHunk, window, cx)
                    })),
            )
            .when(!compact, |row| row.child(Divider::vertical().mx_1()))
            .child(diff_header::jump_to_source(
                &self.editor,
                self.source_path(cx).is_some(),
                cx,
            ))
            .child(file_buttons)
            .when(!compact, |row| row.child(Divider::vertical().mx_1()))
            .child(
                IconButton::new(
                    "solo-diff-toggle-excerpts",
                    if self.showing_full_file {
                        IconName::ChevronDownUp
                    } else {
                        IconName::ChevronUpDown
                    },
                )
                .disabled(
                    self.binary
                        || self.whitespace.pending.is_some()
                        || total == 0 && self.showing_full_file,
                )
                .aria_label(expand_title)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(expand_title))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_showing_full_file(!this.showing_full_file, window, cx)
                })),
            )
            .child(div().flex_1())
            .when(self.whitespace.policy != WhitespacePolicy::Exact, |bar| {
                let mode = diff_header::whitespace_name(self.whitespace.policy);
                let label = if width >= window.rem_size() * 50. {
                    format!("{mode} · {}", ui::t("Read Only"))
                } else {
                    ui::t("Read Only").to_owned()
                };
                bar.child(
                    div()
                        .debug_selector(|| "diff-filtered-preview".into())
                        .mr_2()
                        .overflow_hidden()
                        .child(
                            Label::new(label)
                                .color(Color::Accent)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                )
            })
            .when(!self.binary && width > px(395.), |bar| {
                bar.child(
                    div()
                        .id("diff-hunk-count")
                        .mr_1()
                        .child(Label::new(position).size(LabelSize::Small).single_line())
                        .tooltip(Tooltip::text(ui::t("Difference in Current File"))),
                )
            })
            .child(diff_header::whitespace_picker(
                self.whitespace.policy,
                self.binary,
                cx,
                Self::set_whitespace_policy,
            ))
            .child(controls)
            .child(self.comparison_settings(cx))
            .into_any_element()
    }
}
