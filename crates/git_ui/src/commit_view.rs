mod navigation;

use anyhow::{Context as _, Result};
use buffer_diff::{BufferDiff, WhitespacePolicy};
use collections::HashMap;
use editor::{
    Addon, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer, RowExt,
    SelectionEffects, SplittableEditor,
    actions::{GoToHunk, GoToPreviousHunk},
    display_map::{Block, DisplayRow, ToDisplayPoint},
    hover_markdown_style, multibuffer_context_lines,
    scroll::ScrollAnchor,
};
use futures_lite::future::yield_now;
use git::repository::{CommitDetails, CommitFileStatus, LogOrder, LogSource, RepoPath};
use git::status::{FileStatus, StatusCode, TrackedStatus};
use git::{
    BuildCommitPermalinkParams, GitHostingProviderRegistry, GitRemote, ParsedGitRemote,
    parse_git_remote_url,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, Entity,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement,
    PromptLevel, Render, ScrollHandle, StatefulInteractiveElement as _, Styled, Task, WeakEntity,
    Window, actions,
};
use language::{
    Buffer, BufferId, Capability, DiskState, File, LanguageRegistry, LineEnding,
    OffsetRangeExt as _, ReplicaId, Rope, TextBuffer,
};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use multi_buffer::PathKey;
use navigation::ChangedFile;
use project::{
    Project, ProjectPath, WorktreeId,
    git_store::{CommitDiff, CommitFile, Repository, UnshallowState},
};
use settings::Settings;
use std::{
    any::{Any, TypeId},
    path::PathBuf,
    sync::Arc,
};
use theme::ActiveTheme;
use ui::{ContextMenu, DiffStat, Disclosure, Divider, Tooltip, WithScrollbar, prelude::*};
use util::{ResultExt, paths::PathStyle, rel_path::RelPath, truncate_and_trailoff};
use workspace::item::TabTooltipContent;
use workspace::{
    Item, ItemNavHistory, Workspace, item::ItemEvent, notifications::NotifyTaskExt,
    pane::SaveIntent, searchable::SearchableItemHandle,
};

use crate::commit_tooltip::CommitAvatar;
use crate::diff_header::{self, NextDiffFile, OpenDiffSource, PreviousDiffFile};
use crate::git_panel::GitPanel;

actions!(
    git,
    [
        ApplyCurrentStash,
        PopCurrentStash,
        DropCurrentStash,
        OpenFileAtHead,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ApplyCurrentStash, window, cx| {
            CommitView::apply_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &DropCurrentStash, window, cx| {
            CommitView::remove_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &PopCurrentStash, window, cx| {
            CommitView::pop_stash(workspace, window, cx);
        });
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffLoad {
    Loading,
    Ready,
    Failed,
}

pub struct CommitView {
    commit: CommitDetails,
    comparison_base: Option<git::Oid>,
    editor: Entity<SplittableEditor>,
    message: Entity<Markdown>,
    message_expanded: bool,
    message_scroll_handle: ScrollHandle,
    copy_feedback: Option<Task<()>>,
    stash: Option<usize>,
    multibuffer: Entity<MultiBuffer>,
    repository: Entity<Repository>,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    remote: Option<GitRemote>,
    is_shallow_boundary: bool,
    file_filter: Option<RepoPath>,
    showing_full_file: bool,
    whitespace: WhitespacePolicy,
    reveal_file: Option<RepoPath>,
    files: Arc<[ChangedFile]>,
    single_file_contents: Option<Arc<[CommitFile]>>,
    load_state: DiffLoad,
    _load_diff_task: Task<()>,
}

pub(crate) struct GitBlob {
    pub(crate) path: RepoPath,
    pub(crate) worktree_id: WorktreeId,
    pub(crate) is_deleted: bool,
    pub(crate) is_binary: bool,
    pub(crate) display_name: String,
}

pub(crate) fn worktree_id_for_repo_path(
    repository: &Repository,
    project: &Project,
    path: &RepoPath,
    cx: &App,
) -> Option<WorktreeId> {
    repository
        .repo_path_to_project_path(path, cx)
        .map(|project_path| project_path.worktree_id)
        .or_else(|| {
            let (worktree, _) = project.find_worktree(&repository.work_directory_abs_path, cx)?;
            Some(worktree.read(cx).id())
        })
        .or_else(|| {
            project
                .worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id())
        })
}

struct CommitDiffAddon {
    file_statuses: HashMap<language::BufferId, FileStatus>,
    commit_view: WeakEntity<CommitView>,
}

impl Addon for CommitDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn override_status_for_buffer_id(
        &self,
        buffer_id: language::BufferId,
        _cx: &App,
    ) -> Option<FileStatus> {
        self.file_statuses.get(&buffer_id).copied()
    }

    fn extend_buffer_header_context_menu(
        &self,
        menu: ContextMenu,
        buffer: &language::BufferSnapshot,
        _window: &mut Window,
        cx: &mut App,
    ) -> ContextMenu {
        let file_to_open = buffer.file().and_then(|file| {
            let path = RepoPath::from_rel_path(file.path());
            self.commit_view
                .upgrade()?
                .read(cx)
                .source_path(&path, cx)?;
            Some(path)
        });

        menu.when_some(file_to_open, |menu, file| {
            let commit_view = self.commit_view.clone();
            menu.entry(
                ui::t("Open File in Project"),
                Some(Box::new(OpenFileAtHead)),
                move |window, cx| {
                    commit_view
                        .update(cx, |view, cx| view.open_file_at_head(&file, window, cx))
                        .log_err();
                },
            )
        })
    }
}

const FILE_NAMESPACE_SORT_PREFIX: u64 = 1;

#[derive(Clone, Default)]
pub struct CommitViewOptions {
    /// The zero-based stash index when displaying a stash instead of a regular
    /// commit.
    pub stash: Option<usize>,
    /// Restricts the displayed diff to this repository-relative file path.
    /// When absent, all files in the commit are displayed.
    pub file_filter: Option<RepoPath>,
    /// Loads this repository-relative file first, places the cursor at its
    /// first excerpt, and reveals its header at the top of the viewport.
    /// Other files remain visible in their normal order, subject to
    /// `file_filter`.
    /// If the file is absent from the displayed diff, normal loading is
    /// unchanged.
    pub reveal_file: Option<RepoPath>,
}

impl CommitView {
    pub fn open(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::open_with_options(commit_sha, repo, workspace, options, false, window, cx)
    }

    pub(crate) fn commit_sha(&self) -> &SharedString {
        &self.commit.sha
    }

    pub(crate) fn repository(&self) -> &Entity<Repository> {
        &self.repository
    }

    fn open_with_options(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        ignore_shallow_boundary: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(repository) = repo.upgrade() else {
            return;
        };
        let commit_diff =
            repository
                .read(cx)
                .load_commit_diff(commit_sha.clone(), ignore_shallow_boundary, cx);
        Self::open_diff(
            commit_sha,
            repo,
            workspace,
            options,
            None,
            commit_diff,
            window,
            cx,
        )
    }

    pub(crate) fn compare(
        base: git::Oid,
        target: git::Oid,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(repository) = repo.upgrade() else {
            return;
        };
        if base == target
            || !repository
                .read(cx)
                .git_store()
                .is_some_and(|store| store.read(cx).is_local())
        {
            return;
        }
        let diff = repository.read(cx).compare_commits(base, target, cx);
        Self::open_diff(
            target.to_string(),
            repo,
            workspace,
            Default::default(),
            Some(base),
            diff,
            window,
            cx,
        );
    }

    fn open_diff(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        mut options: CommitViewOptions,
        comparison_base: Option<git::Oid>,
        commit_diff: Task<Result<CommitDiff>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(repository) = repo.upgrade() else {
            return;
        };
        let commit_details = repository.read(cx).show_commit(commit_sha.clone(), cx);
        let notify_workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let (commit_diff, commit_details) = futures::join!(commit_diff, commit_details);
                let commit_diff = commit_diff.context(ui::t("Could not load commit changes"))?;
                let commit_details =
                    commit_details.context(ui::t("Could not load commit details"))?;
                let Some(repo) = repo.upgrade() else {
                    return anyhow::Ok(());
                };
                let stash = options.stash;
                if comparison_base.is_some() {
                    options.file_filter = commit_diff
                        .files
                        .iter()
                        .map(|file| &file.path)
                        .min()
                        .cloned();
                }

                workspace.update_in(cx, |workspace, window, cx| {
                    let project = workspace.project();
                    if comparison_base.is_some()
                        && project.read(cx).active_repository(cx).as_ref() != Some(&repo)
                    {
                        return;
                    }
                    let workspace_entity = cx.entity();
                    let commit_view = cx.new(|cx| {
                        let mut view = CommitView::new(
                            commit_details,
                            commit_diff,
                            repo.clone(),
                            project.clone(),
                            workspace_entity,
                            options,
                            window,
                            cx,
                        );
                        view.comparison_base = comparison_base;
                        view
                    });

                    let pane = workspace.active_pane();
                    pane.update(cx, |pane, cx| {
                        let existing = pane.items().enumerate().find_map(|(index, item)| {
                            let view = item.downcast::<CommitView>()?;
                            let view = view.read(cx);
                            (view.repository == repo
                                && view.commit.sha == commit_sha
                                && view.comparison_base == comparison_base
                                && view.stash == stash)
                                .then_some((index, item.item_id()))
                        });
                        let position = existing.map(|(index, id)| {
                            pane.remove_item(id, false, false, window, cx);
                            index
                        });
                        pane.add_item(Box::new(commit_view), true, true, position, window, cx);
                    })
                })?;
                Ok(())
            })
            .detach_and_notify_err(notify_workspace, window, cx);
    }

    fn new(
        commit: CommitDetails,
        commit_diff: CommitDiff,
        repository: Entity<Repository>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let CommitViewOptions {
            stash,
            file_filter,
            reveal_file,
        } = options;
        let language_registry = project.read(cx).languages().clone();
        let is_shallow_boundary = commit_diff.is_shallow_boundary;
        let showing_full_file =
            file_filter.is_some() && EditorSettings::get_global(cx).file_diff.show_full_file;
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = if file_filter.is_some() {
                MultiBuffer::without_headers(Capability::ReadOnly)
            } else {
                MultiBuffer::new(Capability::ReadOnly)
            };
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });

        let message = cx.new(|cx| {
            Markdown::new(
                commit.message.clone(),
                Some(language_registry.clone()),
                None,
                cx,
            )
        });

        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace.clone(),
                window,
                cx,
            )
            .with_git_comparison();
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);

            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_show_bookmarks(false, cx);
                editor.set_show_breakpoints(false, cx);
                editor.set_show_diff_review_button(true, cx);
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
            });

            editor
        });
        let mut files = commit_diff.files;
        let changed_files = ChangedFile::sorted(&mut files);
        // The repository already fetched the immutable contents for every file. Retain
        // them only in file mode, where switching files replaces the sole excerpt.
        let single_file_contents = file_filter
            .as_ref()
            .map(|_| Arc::from(std::mem::take(&mut files)));
        Self::observe_editor(&editor, cx);
        let snapshot = repository.read(cx).snapshot();
        let remote_url = snapshot
            .remote_upstream_url
            .as_ref()
            .or(snapshot.remote_origin_url.as_ref());

        let remote = remote_url.and_then(|url| {
            let provider_registry = GitHostingProviderRegistry::default_global(cx);
            parse_git_remote_url(provider_registry, url).map(|(host, parsed)| GitRemote {
                host,
                owner: parsed.owner.into(),
                repo: parsed.repo.into(),
            })
        });

        let mut view = Self {
            commit,
            comparison_base: None,
            editor,
            message,
            message_expanded: EditorSettings::get_global(cx)
                .commit_view
                .expand_description,
            message_scroll_handle: ScrollHandle::new(),
            copy_feedback: None,
            multibuffer,
            stash,
            repository,
            project,
            workspace: workspace.downgrade(),
            remote,
            is_shallow_boundary,
            file_filter,
            showing_full_file,
            whitespace: WhitespacePolicy::Exact,
            reveal_file,
            files: changed_files,
            single_file_contents,
            load_state: DiffLoad::Loading,
            _load_diff_task: Task::ready(()),
        };
        view.load_files(files, window, cx);
        view
    }

    fn set_whitespace_policy(
        &mut self,
        policy: WhitespacePolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_filter.is_none()
            || self.load_state != DiffLoad::Ready
            || self.current_file(cx).is_none_or(|file| file.binary)
            || policy == self.whitespace
        {
            return;
        }
        self.whitespace = policy;
        self.load_files(Vec::new(), window, cx);
        cx.notify();
    }

    fn load_files(
        &mut self,
        mut files: Vec<CommitFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let single_file = self.file_filter.is_some();
        if let Some(path) = &self.file_filter
            && let Some(contents) = &self.single_file_contents
            && let Ok(index) = contents.binary_search_by(|file| file.path.cmp(path))
            && let Some(file) = contents.get(index)
        {
            files.push(CommitFile {
                path: file.path.clone(),
                old_text: file.old_text.clone(),
                new_text: file.new_text.clone(),
                is_binary: file.is_binary,
            });
        }
        self.load_state = DiffLoad::Loading;
        let commit_sha = self.commit.sha.clone();
        let repository_clone = self.repository.clone();
        let project_clone = self.project.clone();
        let language_registry = self.project.read(cx).languages().clone();
        let reveal_file_clone = self.reveal_file.clone();
        let collapse_files = !EditorSettings::get_global(cx).commit_view.expand_files;
        let load_files = cx.spawn_in(window, async move |this, cx| {
            let mut file_statuses: HashMap<language::BufferId, FileStatus> = HashMap::default();

            let target_file = reveal_file_clone
                .as_ref()
                .and_then(|target_path| files.iter().position(|file| &file.path == target_path))
                .map(|index| files.remove(index));

            for (index, file) in target_file.into_iter().chain(files).enumerate() {
                let fold = !single_file
                    && (file.is_binary
                        || (collapse_files && reveal_file_clone.as_ref() != Some(&file.path)));
                let (buffer_id, file_status) = Self::append_commit_file(
                    &this,
                    file,
                    &repository_clone,
                    &project_clone,
                    &commit_sha,
                    &language_registry,
                    fold,
                    cx,
                )
                .await?;

                file_statuses.insert(buffer_id, file_status);

                // Without an explicit anchor the initial selection follows the last
                // inserted excerpt, even when the first file is still visible.
                if index == 0 {
                    this.update_in(cx, |this, window, cx| {
                        this.reveal_first_file(buffer_id, window, cx);
                    })?;
                }
            }

            this.update_in(cx, |this, _window, cx| {
                let commit_view = cx.weak_entity();

                this.editor.update(cx, |editor, cx| {
                    editor.rhs_editor().update(cx, |editor, _cx| {
                        editor.register_addon(CommitDiffAddon {
                            file_statuses,
                            commit_view,
                        });
                    });
                });
            })?;

            anyhow::Ok(())
        });
        self._load_diff_task = cx.spawn(async move |this, cx| {
            let loaded = load_files.await;
            this.update(cx, |view, cx| {
                view.load_state = if loaded.log_err().is_some() {
                    DiffLoad::Ready
                } else {
                    DiffLoad::Failed
                };
                cx.notify();
            })
            .log_err();
        });
    }

    fn excerpt_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<BufferDiff>,
        full_file: bool,
        cx: &App,
    ) -> (Vec<std::ops::Range<language::Point>>, u32) {
        let snapshot = buffer.read(cx).snapshot();
        if !full_file {
            let ranges = diff
                .read(cx)
                .snapshot(cx)
                .hunks(&snapshot)
                .map(|hunk| hunk.buffer_range.to_point(&snapshot))
                .collect::<Vec<_>>();
            if !ranges.is_empty() {
                return (ranges, multibuffer_context_lines(cx));
            }
        }
        (vec![language::Point::zero()..snapshot.max_point()], 0)
    }

    async fn append_commit_file(
        commit_view: &WeakEntity<Self>,
        file: CommitFile,
        repository: &Entity<Repository>,
        project: &Entity<Project>,
        commit_sha: &str,
        language_registry: &Arc<LanguageRegistry>,
        fold: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<(BufferId, FileStatus)> {
        let is_created = file.old_text.is_none();
        let is_deleted = file.new_text.is_none();
        let is_binary = file.is_binary;
        let raw_old_text = file.old_text;
        let raw_new_text = file.new_text.unwrap_or_default();
        let old_text = if is_binary { None } else { raw_old_text };
        let new_text = if is_binary {
            ui::t("(binary file not shown)").to_string()
        } else {
            raw_new_text
        };

        let worktree_id = repository
            .read_with(cx, |repository, cx| {
                worktree_id_for_repo_path(repository, project.read(cx), &file.path, cx)
            })
            .context("project has no worktrees")?;

        let short_sha = commit_sha
            .get(0..git::SHORT_SHA_LENGTH)
            .unwrap_or(&commit_sha);
        let file_name = file
            .path
            .file_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| file.path.display(PathStyle::local()).to_string());
        let display_name = format!("{short_sha} - {file_name}");
        let path =
            PathKey::with_sort_prefix(FILE_NAMESPACE_SORT_PREFIX, file.path.as_ref().clone());
        let file = Arc::new(GitBlob {
            path: file.path.clone(),
            is_deleted,
            is_binary,
            worktree_id,
            display_name,
        }) as Arc<dyn language::File>;

        let buffer = build_buffer(new_text, file, language_registry, cx).await?;
        let buffer_id = buffer.update(cx, |buffer, cx| {
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer.remote_id()
        });

        let status_code = match (is_created, is_deleted) {
            (true, _) => StatusCode::Added,
            (_, true) => StatusCode::Deleted,
            (_, _) => StatusCode::Modified,
        };
        let file_status = FileStatus::Tracked(TrackedStatus {
            index_status: status_code,
            worktree_status: StatusCode::Unmodified,
        });

        let buffer_diff = if is_binary {
            cx.update(|_window, cx| {
                let snapshot = buffer.read(cx).snapshot();

                cx.new(|cx| {
                    BufferDiff::new_unchanged(
                        &snapshot,
                        snapshot.language().cloned(),
                        Some(language_registry.clone()),
                        cx,
                    )
                })
            })?
        } else {
            let whitespace = commit_view.read_with(cx, |view, _| view.whitespace)?;
            let base = old_text.map(|mut text| {
                LineEnding::normalize(&mut text);
                Rope::from(text)
            });
            cx.update(|_, cx| BufferDiff::new_read_only_comparison(&buffer, base, whitespace, cx))?
                .await
        };

        let (excerpt_ranges, context_lines) = commit_view.read_with(cx, |view, cx| {
            Self::excerpt_ranges(
                &buffer,
                &buffer_diff,
                view.showing_full_file || is_binary,
                cx,
            )
        })?;

        // Batch the insertion of excerpts and yield between batches, to avoid
        // blocking the main thread when a single file has many hunks.
        const EXCERPT_BATCH_SIZE: usize = 10;
        let total = excerpt_ranges.len();
        let mut batch_end = 0;
        while batch_end < total {
            let is_first_batch = batch_end == 0;
            batch_end = (batch_end + EXCERPT_BATCH_SIZE).min(total);
            let ranges = excerpt_ranges[..batch_end].to_vec();
            commit_view.update_in(cx, |commit_view, window, cx| {
                // Leave the old file in place until the replacement is ready so focus
                // and the current search survive the asynchronous buffer build.
                let previous = if is_first_batch && commit_view.file_filter.is_some() {
                    commit_view
                        .multibuffer
                        .read(cx)
                        .snapshot(cx)
                        .all_buffer_ids()
                        .next()
                } else {
                    None
                };
                commit_view.editor.update(cx, |editor, cx| {
                    if let Some(previous) = previous {
                        editor.remove_excerpts_for_buffer(previous, cx);
                    }
                    editor.update_excerpts_for_path(
                        path.clone(),
                        buffer.clone(),
                        ranges,
                        context_lines,
                        buffer_diff.clone(),
                        cx,
                    );

                    if is_first_batch {
                        editor.split_if_wide(window, cx);
                    }

                    if is_first_batch && fold {
                        editor.rhs_editor().update(cx, |editor, cx| {
                            editor.fold_buffer(buffer_id, cx);
                        });
                    }
                });
            })?;
            if batch_end < total {
                yield_now().await;
            }
        }

        Ok((buffer_id, file_status))
    }

    /// Positions the file's header at the top of the viewport and places the cursor
    /// at the start of its first excerpt, without adding a navigation history entry.
    ///
    /// The buffer must be the first file inserted into the view, with its header
    /// within the initial header-height display rows. Call this before appending
    /// other files so the scroll anchor preserves its position as they are inserted.
    fn reveal_first_file(
        &mut self,
        buffer_id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, cx| {
                if self.file_filter.is_some() {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    // The ordinary "next hunk" action skips a change at row zero.
                    let start = snapshot
                        .diff_hunks()
                        .next()
                        .map(|hunk| language::Point::new(hunk.row_range.start.0, 0))
                        .unwrap_or_else(language::Point::zero);
                    editor.change_selections(
                        SelectionEffects::scroll(editor::scroll::Autoscroll::center())
                            .nav_history(false),
                        window,
                        cx,
                        |selections| selections.select_ranges([start..start]),
                    );
                    return;
                }
                let display_snapshot = editor.display_snapshot(cx);
                let header_height = display_snapshot.buffer_header_height();

                // Since we're guaranteed that the file we're
                // dealing with is the first one for which excerpts
                // are added, we can constrain our search range to
                // simply
                // `DisplayRow(0)..DisplayRow(header_height)`, as
                // the block should always be found within that.
                let header = display_snapshot
                    .blocks_in_range(DisplayRow(0)..DisplayRow(header_height))
                    .find_map(|(row, block)| match block {
                        Block::BufferHeader { excerpt, .. } if excerpt.buffer_id() == buffer_id => {
                            Some((row, excerpt.start_anchor))
                        }
                        Block::FoldedBuffer { first_excerpt, .. }
                            if first_excerpt.buffer_id() == buffer_id =>
                        {
                            Some((row, first_excerpt.start_anchor))
                        }
                        _ => None,
                    });

                if let Some((header_row, anchor)) = header {
                    editor.change_selections(
                        SelectionEffects::no_scroll().nav_history(false),
                        window,
                        cx,
                        |selections| selections.select_ranges([anchor..anchor]),
                    );

                    // The excerpt's anchor points to its first text line, below the file header.
                    // Scrolling to that anchor alone would leave the header above the viewport.
                    //
                    // As such, we use the difference between the header and text display rows as an
                    // offset so the viewport starts at the header while following the text anchor
                    // as other files might be inserted before it.
                    let anchor_row = anchor.to_display_point(&display_snapshot).row().as_f64();
                    let offset = gpui::point(0.0, header_row.as_f64() - anchor_row);

                    editor.set_scroll_anchor(ScrollAnchor { offset, anchor }, window, cx);
                }
            });
        });
    }

    fn render_shallow_boundary_notice(&self, cx: &App) -> impl IntoElement {
        let commit_sha = self.commit.sha.to_string();
        let repository = self.repository.clone();
        let workspace = self.workspace.clone();
        let stash = self.stash;
        let file_filter = self.file_filter.clone();
        let reveal_file = self.reveal_file.clone();
        let unshallow_state = self.repository.read(cx).unshallow_state();
        let can_fetch = !self.project.read(cx).is_via_collab()
            && unshallow_state != UnshallowState::Unshallowed;
        let fetch_in_flight = unshallow_state == UnshallowState::InProgress;
        v_flex()
            .debug_selector(|| "commit-shallow-boundary".into())
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Label::new(ui::t("This commit is at the boundary of a shallow clone."))
                    .color(Color::Muted),
            )
            .child(
                Label::new(
                    ui::t("Its parent history was not fetched, so the changes it introduced cannot be shown."),
                )
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(can_fetch, |this| {
                        let commit_sha = commit_sha.clone();
                        let repository = repository.clone();
                        let workspace = workspace.clone();
                        let file_filter = file_filter.clone();
                        let reveal_file = reveal_file.clone();
                        this.child(
                            Button::new(
                                "fetch-unshallow",
                                if fetch_in_flight {
                                    ui::t("Fetching…")
                                } else {
                                    ui::t("Fetch Missing History")
                                },
                            )
                                .style(ButtonStyle::Filled)
                                .disabled(fetch_in_flight)
                                .tooltip(Tooltip::text(
                                    ui::t("Run `git fetch --unshallow` to download the full history, then show this commit's changes."),
                                ))
                                .on_click(move |_, window, cx| {
                                    let fetch = crate::commit_tooltip::fetch_unshallow(
                                        repository.clone(),
                                        workspace.clone(),
                                        window,
                                        cx,
                                    );
                                    let commit_sha = commit_sha.clone();
                                    let repository = repository.downgrade();
                                    let workspace = workspace.clone();
                                    let file_filter = file_filter.clone();
                                    let reveal_file = reveal_file.clone();
                                    window
                                        .spawn(cx, async move |cx| {
                                            fetch.await?;
                                            cx.update(|window, cx| {
                                                Self::open_with_options(
                                                    commit_sha,
                                                    repository,
                                                    workspace,
                                                    CommitViewOptions {
                                                        stash,
                                                        file_filter,
                                                        reveal_file,
                                                    },
                                                    false,
                                                    window,
                                                    cx,
                                                )
                                            })
                                        })
                                        .detach_and_log_err(cx);
                                }),
                        )
                    })
                    .child(
                        Button::new(
                            "load-shallow-snapshot",
                            if file_filter.is_some() {
                                ui::t("Load File Snapshot")
                            } else {
                                ui::t("Load Full Snapshot")
                            },
                        )
                            .style(ButtonStyle::Outlined)
                            .tooltip(Tooltip::text(if file_filter.is_some() {
                                ui::t("Show this file's full contents at this commit as added.")
                            } else {
                                ui::t("Show every file at this commit as added. This can be slow in large repositories.")
                            }))
                            .on_click(move |_, window, cx| {
                                Self::open_with_options(
                                    commit_sha.clone(),
                                    repository.downgrade(),
                                    workspace.clone(),
                                    CommitViewOptions {
                                        stash,
                                        file_filter: file_filter.clone(),
                                        reveal_file: reveal_file.clone(),
                                    },
                                    true,
                                    window,
                                    cx,
                                );
                            }),
                    ),
            )
    }

    fn render_commit_avatar(
        &self,
        sha: &SharedString,
        size: impl Into<gpui::AbsoluteLength>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        CommitAvatar::new(
            sha,
            Some(self.commit.author_email.clone()),
            self.remote.as_ref(),
        )
        .size(size)
        .render(window, cx)
    }

    fn calculate_changed_lines(&self, cx: &App) -> (u32, u32) {
        self.multibuffer.read(cx).snapshot(cx).total_changed_lines()
    }

    fn open_file_at_head_action(
        &mut self,
        _: &OpenFileAtHead,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.current_file(cx) {
            self.open_file_at_head(&file.path, window, cx);
        }
    }

    fn short_sha(&self) -> &str {
        self.commit
            .sha
            .get(..git::SHORT_SHA_LENGTH)
            .unwrap_or(&self.commit.sha)
    }

    fn cached_parents<'a>(&self, cx: &'a App) -> Option<&'a [git::Oid]> {
        let sha = self.commit.sha.parse::<git::Oid>().ok()?;
        let graph = self
            .repository
            .read(cx)
            .get_graph_data(LogSource::All, LogOrder::default())?;
        let index = *graph.commit_oid_to_index.get(&sha)?;
        graph
            .commit_data
            .get(index)
            .map(|commit| commit.parents.as_slice())
    }

    fn parent_title(parents: Option<&[git::Oid]>, added: bool) -> SharedString {
        match parents {
            Some([]) => ui::t("Empty Revision").into(),
            Some([first, ..]) => first.display_short().into(),
            None if added => ui::t("File not present in this revision").into(),
            None => ui::t("First Parent").into(),
        }
    }

    fn revisions(&self, cx: &App) -> (SharedString, SharedString) {
        let file = self.current_file(cx);
        let mut left = match self.comparison_base {
            Some(base) => base.display_short().into(),
            None => Self::parent_title(
                self.cached_parents(cx),
                file.is_some_and(|file| file.status == CommitFileStatus::Added),
            ),
        };
        if let Some(path) = &self.file_filter {
            left = format!("{left}   {}", path.as_unix_str()).into();
        }
        let mut right = match self.stash {
            Some(index) => format!("stash@{{{index}}} · {}", self.short_sha()),
            None => self.short_sha().to_owned(),
        };
        if let Some(file) = file {
            if file.status == CommitFileStatus::Deleted {
                right.push_str(" · ");
                right.push_str(ui::t("Deleted file"));
            }
            if file.binary {
                right.push_str(" · ");
                right.push_str(ui::t("Binary"));
            } else if self.whitespace != WhitespacePolicy::Exact
                && self
                    .multibuffer
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .is_none()
            {
                right.push_str(" · ");
                right.push_str(ui::t("No text differences"));
            }
        }
        (left, right.into())
    }

    fn formatted_date(&self, cx: &App) -> String {
        time::OffsetDateTime::from_unix_timestamp(self.commit.commit_timestamp)
            .map(|date| {
                crate::git_timestamp::format_git_timestamp(
                    date,
                    time_format::TimestampFormat::MediumAbsolute,
                    cx,
                )
            })
            .unwrap_or_default()
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .w_full()
                    .h_8()
                    .child(gpui::container_query(cx.processor(
                        |view, size: gpui::Size<Pixels>, window, cx| {
                            view.render_summary(size.width / window.rem_size(), window, cx)
                                .into_any_element()
                        },
                    ))),
            )
            .when(self.message_expanded, |header| {
                let author = format!("{} <{}>", self.commit.author_name, self.commit.author_email);
                let markdown_style = MarkdownStyle {
                    soft_break_as_hard_break: true,
                    ..hover_markdown_style(window, cx)
                };
                header.child(
                    v_flex()
                        .w_full()
                        .px_3()
                        .pb_2()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .flex_wrap()
                                .child(Label::new(author).size(LabelSize::Small).truncate())
                                .child(
                                    Label::new(self.formatted_date(cx))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .when(self.stash.is_none(), |row| {
                                    row.child(self.copy_button(cx)).child(self.commit_links())
                                }),
                        )
                        .when(!self.commit.message.trim().is_empty(), |details| {
                            details.child(
                                div()
                                    .relative()
                                    .w_full()
                                    .child(
                                        div()
                                            .id("commit-message")
                                            .w_full()
                                            .text_sm()
                                            .max_h(window.line_height() * 10.)
                                            .overflow_y_scroll()
                                            .track_scroll(&self.message_scroll_handle)
                                            .child(MarkdownElement::new(
                                                self.message.clone(),
                                                markdown_style,
                                            )),
                                    )
                                    .vertical_scrollbar_for(
                                        &self.message_scroll_handle,
                                        window,
                                        cx,
                                    ),
                            )
                        }),
                )
            })
    }

    fn render_summary(
        &self,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loaded = self.load_state == DiffLoad::Ready && !self.multibuffer.read(cx).is_empty();
        let compact = width < 40.;
        let navigation = self.render_file_navigation(compact, cx);
        let show_subject = !compact || navigation.is_none();
        let subject = self
            .commit
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        let description = if self.message_expanded {
            ui::t("Fold Commit Description")
        } else {
            ui::t("Expand Commit Description")
        };
        let author = format!("{} <{}>", self.commit.author_name, self.commit.author_email);
        let (additions, deletions) = self.calculate_changed_lines(cx);
        let has_hunks = additions > 0 || deletions > 0;
        h_flex()
            .debug_selector(|| "commit-summary".into())
            .w_full()
            .h_full()
            .overflow_hidden()
            .px_1()
            .gap_0p5()
            .when(loaded, |row| {
                row.child(self.hunk_buttons(has_hunks, cx))
                    .when(!compact, |row| row.child(Divider::vertical().mx_1()))
            })
            .children(navigation)
            .when(loaded, |row| {
                row.when(!compact, |row| row.child(Divider::vertical().mx_1()))
                    .child(self.context_button(cx))
            })
            .child(
                Disclosure::new("commit-message-disclosure", self.message_expanded)
                    .tooltip(Tooltip::text(description))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.message_expanded = !view.message_expanded;
                        cx.notify();
                    })),
            )
            .when(width >= 50., |row| {
                row.child(
                    h_flex()
                        .id("commit-author")
                        .gap_1()
                        .max_w(rems(10.))
                        .overflow_hidden()
                        .child(self.render_commit_avatar(
                            &self.commit.sha,
                            rems_from_px(16_f32),
                            window,
                            cx,
                        ))
                        .child(
                            Label::new(self.commit.author_name.clone())
                                .size(LabelSize::Small)
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(author)),
                )
            })
            .when(show_subject, |row| {
                row.child(
                    div()
                        .id("commit-subject")
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Label::new(subject.clone())
                                .size(LabelSize::Small)
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(subject)),
                )
            })
            .when(!show_subject, |row| row.child(div().flex_1()))
            .when(width >= 65., |row| {
                row.child(
                    Label::new(self.formatted_date(cx))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(loaded, |row| {
                row.when(width >= 55. && has_hunks, |row| {
                    row.child(DiffStat::new(
                        "commit-line-count",
                        additions as usize,
                        deletions as usize,
                    ))
                })
                .child(Self::search_button())
            })
            .when(loaded, |row| {
                row.when(self.file_filter.is_some(), |row| {
                    row.child(diff_header::whitespace_picker(
                        self.whitespace,
                        self.current_file(cx).is_none_or(|file| file.binary),
                        cx,
                        Self::set_whitespace_policy,
                    ))
                })
                .child(diff_header::comparison_modes(&self.editor, cx))
            })
    }

    fn copy_button(&self, cx: &Context<Self>) -> IconButton {
        let sha = self.commit.sha.clone();
        let copied = self.copy_feedback.is_some();
        IconButton::new(
            "sha",
            if copied {
                IconName::Check
            } else {
                IconName::Copy
            },
        )
        .aria_label(ui::t("Copy Commit SHA"))
        .icon_size(IconSize::Small)
        .icon_color(if copied { Color::Success } else { Color::Muted })
        .tooltip(move |_, cx| Tooltip::with_meta(ui::t("Copy Commit SHA"), None, sha.clone(), cx))
        .on_click(cx.listener(|view, _, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(view.commit.sha.to_string()));
            view.copy_feedback = Some(cx.spawn(async |view, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                view.update(cx, |view, cx| {
                    view.copy_feedback = None;
                    cx.notify();
                })
                .log_err();
            }));
            cx.notify();
        }))
    }

    fn render_empty_diff(&self, cx: &Context<Self>) -> impl IntoElement {
        let label = match self.load_state {
            DiffLoad::Failed => ui::t("Could not load commit changes"),
            DiffLoad::Loading => ui::t("Loading changes…"),
            DiffLoad::Ready if self.file_filter.is_some() => ui::t("No changes for this file"),
            DiffLoad::Ready => ui::t("No changes"),
        };
        h_flex()
            .flex_1()
            .w_full()
            .gap_2()
            .justify_center()
            .child(Label::new(label).color(Color::Muted))
            .when(self.load_state == DiffLoad::Failed, |row| {
                row.child(
                    Button::new("retry-commit-diff", ui::t("Retry")).on_click(cx.listener(
                        |view, _, window, cx| {
                            if let Some(base) = view.comparison_base {
                                if let Ok(target) = view.commit.sha.parse() {
                                    Self::compare(
                                        base,
                                        target,
                                        view.repository.downgrade(),
                                        view.workspace.clone(),
                                        window,
                                        cx,
                                    );
                                }
                                return;
                            }
                            Self::open(
                                view.commit.sha.to_string(),
                                view.repository.downgrade(),
                                view.workspace.clone(),
                                CommitViewOptions {
                                    stash: view.stash,
                                    file_filter: view.file_filter.clone(),
                                    reveal_file: view.reveal_file.clone(),
                                },
                                window,
                                cx,
                            );
                        },
                    )),
                )
            })
    }

    fn apply_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            ui::t("Apply"),
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!(ui::t("Stash has changed, not applying")));
                    }
                    Ok(repo.stash_apply(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn pop_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            ui::t("Pop"),
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!(ui::t("Stash has changed, pop aborted")));
                    }
                    Ok(repo.stash_pop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn remove_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            ui::t("Drop"),
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!(ui::t("Stash has changed, drop aborted")));
                    }
                    Ok(repo.stash_drop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await??,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn stash_action<AsyncFn>(
        workspace: &mut Workspace,
        str_action: &str,
        window: &mut Window,
        cx: &mut App,
        callback: AsyncFn,
    ) where
        AsyncFn: AsyncFnOnce(
                Entity<Repository>,
                &SharedString,
                usize,
                Entity<CommitView>,
                WeakEntity<Workspace>,
                &mut AsyncWindowContext,
            ) -> anyhow::Result<()>
            + 'static,
    {
        let Some(commit_view) = workspace.active_item_as::<CommitView>(cx) else {
            return;
        };
        let Some(stash) = commit_view.read(cx).stash else {
            return;
        };
        let sha = commit_view.read(cx).commit.sha.clone();
        let answer = window.prompt(
            PromptLevel::Info,
            &if ui::is_chinese() {
                format!("要{}贮藏 stash@{{{}}} 吗？", str_action, stash)
            } else {
                format!("{} stash@{{{}}}?", str_action, stash)
            },
            None,
            &[
                gpui::PromptButton::new(str_action.to_owned()),
                gpui::PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );

        let workspace_weak = workspace.weak_handle();
        let commit_view_entity = commit_view;

        window
            .spawn(cx, async move |cx| {
                if answer.await != Ok(0) {
                    return anyhow::Ok(());
                }

                let Some(workspace) = workspace_weak.upgrade() else {
                    return Ok(());
                };

                let repo = workspace.update(cx, |workspace, cx| {
                    workspace
                        .panel::<GitPanel>(cx)
                        .and_then(|p| p.read(cx).active_repository.clone())
                });

                let Some(repo) = repo else {
                    return Ok(());
                };

                callback(repo, &sha, stash, commit_view_entity, workspace_weak, cx).await?;
                anyhow::Ok(())
            })
            .detach_and_notify_err(workspace.weak_handle(), window, cx);
    }

    async fn close_commit_view(
        commit_view: Entity<CommitView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> anyhow::Result<()> {
        workspace
            .update_in(cx, |workspace, window, cx| {
                let active_pane = workspace.active_pane();
                let commit_view_id = commit_view.entity_id();
                active_pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(commit_view_id, SaveIntent::Skip, window, cx)
                })
            })?
            .await?;
        anyhow::Ok(())
    }
}

impl language::File for GitBlob {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::local()
    }

    fn path(&self) -> &Arc<RelPath> {
        self.path.as_ref()
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.display_name.as_ref()
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _cx: &App) -> language::proto::File {
        unimplemented!()
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        !self.is_binary
    }
}

pub(crate) async fn build_buffer(
    mut text: String,
    blob: Arc<dyn File>,
    language_registry: &Arc<language::LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Buffer>> {
    let line_ending = LineEnding::detect(&text);
    LineEnding::normalize(&mut text);
    let text = Rope::from(text);
    let language =
        cx.update(|_, cx| language_registry.language_for_file(&blob, Some(&text), cx))?;
    let language = if let Some(language_id) = language {
        language_registry
            .load_language(language_id)
            .await
            .ok()
            .and_then(|e| e.log_err())
    } else {
        None
    };
    let buffer = cx.new(|cx| {
        let buffer = TextBuffer::new_normalized(
            ReplicaId::LOCAL,
            cx.entity_id().as_non_zero_u64().into(),
            line_ending,
            text,
        );
        let mut buffer = Buffer::build(buffer, Some(blob), Capability::ReadWrite, cx);
        buffer.set_language_registry(language_registry.clone());
        buffer.set_language_async(language, cx);
        buffer
    });
    Ok(buffer)
}

impl EventEmitter<EditorEvent> for CommitView {}

impl Focusable for CommitView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for CommitView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitCommit).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        if let Some(base) = self.comparison_base {
            return format!("{} → {}", base.display_short(), self.short_sha()).into();
        }
        let short_sha = self.commit.sha.get(0..7).unwrap_or(&*self.commit.sha);
        let subject = truncate_and_trailoff(self.commit.message.split('\n').next().unwrap(), 20);
        format!("{short_sha} — {subject}").into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        let short_sha = self.commit.sha.get(0..16).unwrap_or(&*self.commit.sha);
        let subject = self.commit.message.split('\n').next().unwrap();

        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let subject = subject.to_string();
            let short_sha = short_sha.to_string();

            move |_, _| {
                v_flex()
                    .child(Label::new(subject.clone()))
                    .child(
                        Label::new(short_sha.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Commit View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.read(cx).rhs_editor().clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        // Search both sides without asking the search toolbar to add another view switch.
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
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
            });
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn can_split(&self) -> bool {
        // A split shares the completed excerpts and file statuses. The in-flight task
        // belongs to this view and would be cancelled if it closed before completion.
        self.load_state == DiffLoad::Ready
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let file_statuses = self
            .editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .addon::<CommitDiffAddon>()
            .map(|addon| addon.file_statuses.clone())
            .unwrap_or_default();
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let project = self.project.clone();
        let diff_view_style = self.editor.read(cx).diff_view_style();
        // File navigation replaces excerpts, so a split of a filtered comparison
        // must have its own multibuffer even though both share the same Git blobs.
        let multibuffer = if self.file_filter.is_some() {
            cx.new(|cx| {
                let mut buffer = MultiBuffer::without_headers(Capability::ReadOnly);
                buffer.set_all_diff_hunks_expanded(cx);
                buffer
            })
        } else {
            self.multibuffer.clone()
        };
        Task::ready(Some(cx.new(|cx| {
            let commit_view = cx.weak_entity();
            let editor = cx.new(|cx| {
                let editor = SplittableEditor::new(
                    diff_view_style,
                    multibuffer.clone(),
                    project.clone(),
                    workspace_entity.clone(),
                    window,
                    cx,
                )
                .with_git_comparison();
                editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
                editor.rhs_editor().update(cx, |editor, cx| {
                    editor.set_show_bookmarks(false, cx);
                    editor.set_show_breakpoints(false, cx);
                    editor.set_show_diff_review_button(true, cx);
                    editor.set_allow_git_diff_scrollbar_markers(self.showing_full_file, cx);
                    editor.register_addon(CommitDiffAddon {
                        file_statuses,
                        commit_view,
                    });
                });
                editor
            });
            let language_registry = project.read(cx).languages().clone();
            let message = cx.new(|cx| {
                Markdown::new(
                    self.commit.message.clone(),
                    Some(language_registry),
                    None,
                    cx,
                )
            });
            Self::observe_editor(&editor, cx);
            let mut view = Self {
                editor,
                message,
                message_expanded: self.message_expanded,
                message_scroll_handle: ScrollHandle::new(),
                copy_feedback: None,
                multibuffer,
                commit: self.commit.clone(),
                comparison_base: self.comparison_base,
                stash: self.stash,
                repository: self.repository.clone(),
                project: self.project.clone(),
                workspace: self.workspace.clone(),
                remote: self.remote.clone(),
                is_shallow_boundary: self.is_shallow_boundary,
                file_filter: self.file_filter.clone(),
                showing_full_file: self.showing_full_file,
                whitespace: self.whitespace,
                reveal_file: self.reveal_file.clone(),
                files: self.files.clone(),
                single_file_contents: self.single_file_contents.clone(),
                load_state: self.load_state,
                _load_diff_task: Task::ready(()),
            };
            if view.file_filter.is_some() {
                view.load_files(Vec::new(), window, cx);
            }
            view
        })))
    }
}

impl Render for CommitView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_stash = self.stash.is_some();

        v_flex()
            .key_context(if is_stash { "StashDiff" } else { "CommitDiff" })
            .on_action(cx.listener(Self::open_file_at_head_action))
            .on_action(cx.listener(|view, _: &OpenDiffSource, window, cx| {
                view.open_file_at_head_action(&OpenFileAtHead, window, cx);
            }))
            .on_action(cx.listener(|view, _: &PreviousDiffFile, window, cx| {
                view.move_by_file(-1, window, cx);
            }))
            .on_action(cx.listener(|view, _: &NextDiffFile, window, cx| {
                view.move_by_file(1, window, cx);
            }))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(window, cx))
            .map(|view| {
                if self.is_shallow_boundary {
                    view.child(self.render_shallow_boundary_notice(cx))
                } else if self.load_state == DiffLoad::Failed
                    || self.multibuffer.read(cx).is_empty()
                {
                    view.child(self.render_empty_diff(cx))
                } else {
                    let (left, right) = self.revisions(cx);
                    view.child(diff_header::revision_bar(&self.editor, left, right, cx))
                        .child(div().flex_1().min_h_0().child(self.editor.clone()))
                }
            })
    }
}

impl CommitView {
    fn hunk_buttons(&self, has_hunks: bool, cx: &App) -> impl IntoElement {
        let focus = self.focus_handle(cx);
        let previous = focus.clone();
        h_flex()
            .gap_0p5()
            .child(
                IconButton::new("previous-commit-hunk", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Go to Previous Hunk"))
                    .disabled(!has_hunks)
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("Go to Previous Hunk"),
                        &GoToPreviousHunk,
                        &focus,
                    ))
                    .on_click(move |_, window, cx| {
                        previous.focus(window, cx);
                        previous.dispatch_action(&GoToPreviousHunk, window, cx);
                    }),
            )
            .child(
                IconButton::new("next-commit-hunk", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Go to Next Hunk"))
                    .disabled(!has_hunks)
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("Go to Next Hunk"),
                        &GoToHunk,
                        &focus,
                    ))
                    .on_click(move |_, window, cx| {
                        focus.focus(window, cx);
                        focus.dispatch_action(&GoToHunk, window, cx);
                    }),
            )
    }

    fn search_button() -> IconButton {
        IconButton::new("buffer-search", IconName::MagnifyingGlass)
            .icon_size(IconSize::Small)
            .aria_label(ui::t("Buffer Search"))
            .tooltip(move |_, cx| {
                Tooltip::for_action(
                    ui::t("Buffer Search"),
                    &zed_actions::buffer_search::Deploy::find(),
                    cx,
                )
            })
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(zed_actions::buffer_search::Deploy::find()), cx);
            })
    }

    fn commit_links(&self) -> impl IntoElement {
        let is_stash = self.stash.is_some();
        let commit_sha = self.commit.sha.clone();

        let remote_info = self.remote.as_ref().map(|remote| {
            let provider = remote.host.name();
            let parsed_remote = ParsedGitRemote {
                owner: remote.owner.as_ref().into(),
                repo: remote.repo.as_ref().into(),
            };
            let params = BuildCommitPermalinkParams { sha: &commit_sha };
            let url = remote
                .host
                .build_commit_permalink(&parsed_remote, params)
                .to_string();
            (provider, url)
        });

        let sha_for_graph = commit_sha.to_string();

        h_flex().gap_0p5().when(!is_stash, |this| {
            this.child(
                IconButton::new("show-in-git-graph", IconName::GitGraph)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(ui::t("Show in Git Graph")))
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(
                            Box::new(crate::git_graph::OpenAtCommit {
                                sha: sha_for_graph.clone(),
                            }),
                            cx,
                        );
                    }),
            )
            .children(remote_info.map(|(provider_name, url)| {
                let icon = ui::git_hosting_provider_icon(provider_name.as_str());

                IconButton::new("view_on_provider", icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(if ui::is_chinese() {
                        format!("在 {} 上查看", provider_name)
                    } else {
                        format!("View on {}", provider_name)
                    }))
                    .on_click(move |_, _, cx| cx.open_url(&url))
            }))
        })
    }
}

fn stash_matches_index(sha: &str, stash_index: usize, repo: &Repository) -> bool {
    repo.stash_entries
        .entries
        .get(stash_index)
        .map(|entry| entry.oid.to_string() == sha)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{EmptyView, TestAppContext, UpdateGlobal, VisualTestContext};
    use indoc::indoc;
    use language::{Language, LanguageConfig, LanguageMatcher, markdown_lang};
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::{ItemHandle, MultiWorkspace};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    /// Opens a commit view for a commit that modifies `a.txt` and `b.txt`.
    async fn open_test_commit_view(
        file_filter: Option<RepoPath>,
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        let diff = CommitDiff {
            files: ["a.txt", "b.txt"]
                .map(|path| CommitFile {
                    path: RepoPath::new(path).expect("valid repository path"),
                    old_text: Some(format!("{path} old\n")),
                    new_text: Some(format!("{path} new\n")),
                    is_binary: false,
                })
                .into(),
            is_shallow_boundary: false,
        };
        open_test_comparison(
            diff,
            CommitViewOptions {
                file_filter,
                ..Default::default()
            },
            cx,
        )
        .await
    }

    async fn open_test_comparison(
        commit_diff: CommitDiff,
        options: CommitViewOptions,
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "a.txt": "a new\n", "b.txt": "b new\n" }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Subject\n\nA longer description.".into(),
            ..Default::default()
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();
        (commit_view, cx)
    }

    fn folded_files(commit_view: &CommitView, cx: &App) -> usize {
        let editor = commit_view.editor.read(cx).rhs_editor().read(cx);
        commit_view
            .multibuffer
            .read(cx)
            .all_buffers()
            .iter()
            .filter(|buffer| editor.is_buffer_folded(buffer.read(cx).remote_id(), cx))
            .count()
    }

    #[gpui::test]
    async fn test_commit_view_opens_with_defaults(cx: &mut TestAppContext) {
        init_test(cx);
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(!commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 0);
        });
    }

    #[gpui::test]
    async fn test_commit_view_file_and_hunk_navigation_preserves_read_only_buffers(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (view, cx) = open_test_commit_view(None, cx).await;
        let current_index =
            |cx: &VisualTestContext| view.read_with(cx, |view, cx| view.current_file_index(cx));
        cx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(0));
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(1));
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(1));
        cx.dispatch_action(PreviousDiffFile);
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(0));
        cx.dispatch_action(GoToHunk);
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(1));
        cx.dispatch_action(GoToPreviousHunk);
        cx.run_until_parked();
        assert_eq!(current_index(cx), Some(0));
        view.read_with(cx, |view, cx| {
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            assert!(
                view.multibuffer
                    .read(cx)
                    .all_buffers_iter()
                    .all(|buffer| buffer.read(cx).read_only())
            );
        });
        cx.dispatch_action(OpenFileAtHead);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let workspace = view.workspace.upgrade().expect("workspace");
            let editor = workspace
                .read(cx)
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("source editor");
            assert_eq!(editor.read(cx).text(cx), "a new\n");
        });
    }

    #[gpui::test]
    async fn test_commit_view_filtered_navigation_replaces_the_only_excerpt(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let path = RepoPath::new("b.txt").expect("path");
        let (view, cx) = open_test_commit_view(Some(path), cx).await;
        cx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        let check = |cx: &VisualTestContext, expected: &str, index| {
            view.read_with(cx, |view, cx| {
                let buffer = view.multibuffer.read(cx);
                assert!(buffer.read_only());
                assert!(!buffer.snapshot(cx).show_headers());
                assert_eq!(buffer.all_buffers().len(), 1);
                assert_eq!(view.current_file_index(cx), Some(index));
                assert_eq!(
                    view.current_file(cx).expect("file").path.as_unix_str(),
                    expected
                );
                assert_eq!(
                    view.file_filter.as_ref().expect("filter").as_unix_str(),
                    expected
                );
            })
        };
        check(cx, "b.txt", 1);
        cx.dispatch_action(PreviousDiffFile);
        cx.run_until_parked();
        check(cx, "a.txt", 0);
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        check(cx, "b.txt", 1);
    }

    #[gpui::test]
    async fn test_commit_view_single_file_context_and_layout_controls(cx: &mut TestAppContext) {
        init_test(cx);
        let (view, cx) = open_context_comparison(cx).await;
        cx.update(|window, cx| {
            window.activate_window();
            view.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            assert_eq!(snapshot.excerpts().count(), 1);
            assert!(snapshot.text().contains("original 0\n"));
            assert!(snapshot.text().contains("original 119\n"));
            let cursor = view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .selections
                .newest_anchor()
                .head();
            let first = snapshot.diff_hunks().next().expect("first difference");
            assert_eq!(
                multi_buffer::ToPoint::to_point(&cursor, &snapshot).row,
                first.row_range.start.0
            );
        });
        let click = |name, cx: &mut VisualTestContext| {
            let control = cx.debug_bounds(name).expect("comparison control");
            cx.simulate_click(control.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click("git-diff-unified", cx);
        view.read_with(cx, |view, cx| assert!(!view.editor.read(cx).is_split()));
        let start = language::Point::new(20, 2);
        let end = language::Point::new(20, 6);
        view.update_in(cx, |view, window, cx| {
            let buffer = view
                .multibuffer
                .read(cx)
                .all_buffers_iter()
                .next()
                .expect("buffer");
            let anchor = |point| {
                view.multibuffer
                    .read(cx)
                    .buffer_point_to_anchor(&buffer, point, cx)
                    .expect("selection")
            };
            let reversed = anchor(end)..anchor(start);
            view.editor
                .read(cx)
                .rhs_editor()
                .clone()
                .update(cx, |editor, cx| {
                    editor.change_selections(
                        SelectionEffects::no_scroll(),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([reversed]);
                        },
                    );
                });
        });
        cx.run_until_parked();
        click("commit-toggle-context", cx);
        view.read_with(cx, |view, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            assert_eq!(snapshot.excerpts().count(), 2);
            assert!(!snapshot.text().contains("original 0\n"));
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let selection = view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .selections
                .newest_anchor();
            let point = |anchor| {
                let (anchor, buffer) = snapshot.anchor_to_buffer_anchor(anchor).expect("selection");
                language::ToPoint::to_point(&anchor, buffer)
            };
            assert_eq!(point(selection.head()), start);
            assert_eq!(point(selection.tail()), end);
        });
        click("git-diff-side-by-side", cx);
        view.read_with(cx, |view, cx| assert!(view.editor.read(cx).is_split()));
        cx.dispatch_action(NextDiffFile);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.current_file_index(cx), Some(1));
            assert_eq!(view.multibuffer.read(cx).snapshot(cx).excerpts().count(), 2);
        });
        click("commit-toggle-context", cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.multibuffer.read(cx).snapshot(cx).excerpts().count(), 1);
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });
        cx.update(|_, cx| {
            assert!(view.to_searchable_item_handle(cx).is_some());
            assert!(
                view.act_as_type(TypeId::of::<SplittableEditor>(), cx)
                    .is_none()
            );
        });
    }

    #[test]
    fn test_commit_view_parent_title_distinguishes_missing_history_root_and_merge() {
        let first = git::Oid::from_bytes(&[1; 20]).expect("first parent");
        let second = git::Oid::from_bytes(&[2; 20]).expect("second parent");
        assert_eq!(CommitView::parent_title(None, false), ui::t("First Parent"));
        assert_eq!(
            CommitView::parent_title(Some(&[]), true),
            ui::t("Empty Revision")
        );
        assert_eq!(
            CommitView::parent_title(Some(&[first, second]), false),
            first.display_short()
        );
    }

    #[gpui::test]
    async fn test_commit_view_single_file_has_one_toolbar_at_narrow_and_wide_widths(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (view, cx) = open_context_comparison(cx).await;
        view.read_with(cx, |item, cx| {
            assert!(
                item.act_as_type(TypeId::of::<SplittableEditor>(), &view, cx)
                    .is_none()
            );
            assert!(item.as_searchable(&view, cx).is_some());
        });
        for width in [1100., 360.] {
            cx.simulate_resize(gpui::size(px(width), px(450.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            let header = cx.debug_bounds("commit-summary").expect("summary");
            for name in [
                "diff-file-navigation",
                "commit-toggle-context",
                "diff-whitespace-policy",
                "git-diff-side-by-side",
                "git-diff-unified",
            ] {
                let control = cx.debug_bounds(name).expect("control");
                assert!(
                    header.contains(&control.center()) && control.right() <= header.right(),
                    "{name} {header:?} {control:?}"
                );
            }
            let revisions = cx.debug_bounds("git-diff-revisions").expect("revisions");
            assert!((revisions.top() - header.bottom()).abs() <= px(2.));
            view.read_with(cx, |view, cx| {
                assert!(view.revisions(cx).0.ends_with("a.txt"))
            });
        }
    }

    #[gpui::test]
    async fn test_commit_view_whitespace_navigation_uses_original_text(cx: &mut TestAppContext) {
        init_test(cx);
        let old = (0..80)
            .map(|row| format!("source {row}\n"))
            .collect::<String>();
        let new = old
            .replace("source 10\n", "  source 10  \n")
            .replace("source 31\n", "source   31\n")
            .replace("source 67\n", "updated 67\n");
        let diff = CommitDiff {
            files: vec![
                CommitFile {
                    path: RepoPath::new("a.txt").expect("path"),
                    old_text: Some(old.clone()),
                    new_text: Some(new.clone()),
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("b.txt").expect("path"),
                    old_text: Some("b = 1\n".into()),
                    new_text: Some("b=1\n".into()),
                    is_binary: false,
                },
            ],
            is_shallow_boundary: false,
        };
        let (view, cx) = open_test_comparison(
            diff,
            CommitViewOptions {
                file_filter: Some(RepoPath::new("a.txt").expect("path")),
                ..Default::default()
            },
            cx,
        )
        .await;
        cx.update(|window, cx| {
            window.activate_window();
            view.focus_handle(cx).focus(window, cx);
            window.draw(cx).clear(cx);
        });
        let trigger = cx
            .debug_bounds("diff-whitespace-policy")
            .expect("whitespace menu");
        cx.simulate_click(trigger.center(), gpui::Modifiers::none());
        // PopoverMenu defers focus until its dispatch tree is attached.
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
        assert!(
            cx.debug_bounds("MENU_ITEM-Ignore All Whitespace")
                .or_else(|| cx.debug_bounds("MENU_ITEM-忽略全部空白"))
                .is_some()
        );
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.whitespace, WhitespacePolicy::TrimEdges);
            assert_eq!(
                diff_header::hunk_position(view.editor.read(cx), cx),
                Some((1, 2))
            );
        });
        view.update_in(cx, |view, window, cx| {
            view.set_whitespace_policy(WhitespacePolicy::IgnoreAll, window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(
                diff_header::hunk_position(view.editor.read(cx), cx),
                Some((1, 1))
            );
            assert_eq!(view.calculate_changed_lines(cx), (1, 1));
            let multi = view.multibuffer.read(cx);
            let buffer = multi.all_buffers_iter().next().expect("revision");
            assert!(buffer.read(cx).read_only());
            assert_eq!(buffer.read(cx).text(), new);
            let diff = multi.diff_for(buffer.read(cx).remote_id()).expect("diff");
            assert!(diff.read(cx).operations().is_none());
            assert_eq!(diff.read(cx).base_text_string(cx), Some(old));
        });
        view.update_in(cx, |view, window, cx| view.move_by_file(1, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.current_file_index(cx), Some(1));
            assert_eq!(view.calculate_changed_lines(cx), (0, 0));
            assert!(view.revisions(cx).1.contains(ui::t("No text differences")));
        });
        view.update_in(cx, |view, window, cx| {
            view.set_whitespace_policy(WhitespacePolicy::Exact, window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.calculate_changed_lines(cx), (1, 1));
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });
    }

    async fn open_context_comparison(
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        let old = (0..120)
            .map(|row| format!("original {row}\n"))
            .collect::<String>();
        let new = old
            .replace("original 20\n", "changed 20\n")
            .replace("original 94\n", "changed 94\n");
        let diff = CommitDiff {
            files: ["a.txt", "b.txt"]
                .map(|path| CommitFile {
                    path: RepoPath::new(path).expect("path"),
                    old_text: Some(old.clone()),
                    new_text: Some(new.clone()),
                    is_binary: false,
                })
                .into(),
            is_shallow_boundary: false,
        };
        open_test_comparison(
            diff,
            CommitViewOptions {
                file_filter: Some(RepoPath::new("a.txt").expect("path")),
                ..Default::default()
            },
            cx,
        )
        .await
    }

    #[gpui::test]
    async fn test_commit_view_single_file_honors_context_preference(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .git
                        .get_or_insert_default()
                        .file_diff
                        .get_or_insert_default()
                        .show_full_file = Some(false);
                })
            })
        });
        let (view, cx) = open_context_comparison(cx).await;
        view.read_with(cx, |view, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            assert_eq!(snapshot.excerpts().count(), 2);
            assert!(!snapshot.show_headers());
            let cursor = view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .selections
                .newest_anchor()
                .head();
            let first = snapshot.diff_hunks().next().expect("first difference");
            assert_eq!(
                multi_buffer::ToPoint::to_point(&cursor, &snapshot).row,
                first.row_range.start.0
            );
        });
    }

    #[gpui::test]
    async fn test_commit_view_distinguishes_deleted_and_binary_stash_files(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let removed = RepoPath::new("removed.txt").expect("path");
        let diff = CommitDiff {
            files: vec![
                CommitFile {
                    path: removed.clone(),
                    old_text: Some("gone\n".into()),
                    new_text: None,
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("binary.dat").expect("path"),
                    old_text: None,
                    new_text: Some(String::new()),
                    is_binary: true,
                },
            ],
            is_shallow_boundary: false,
        };
        let (view, cx) = open_test_comparison(
            diff,
            CommitViewOptions {
                stash: Some(2),
                reveal_file: Some(removed.clone()),
                ..Default::default()
            },
            cx,
        )
        .await;
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.current_file_index(cx), Some(1));
            assert!(view.source_path(&removed, cx).is_none());
            let (left, right) = view.revisions(cx);
            assert_eq!(left, ui::t("First Parent"));
            assert!(right.starts_with("stash@{2}"));
            assert!(right.contains(ui::t("Deleted file")));
            view.move_by_file(-1, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let (left, right) = view.revisions(cx);
            assert_eq!(left, ui::t("File not present in this revision"));
            assert!(right.contains(ui::t("Binary")));
            assert_eq!(folded_files(view, cx), 1);
        });
    }

    #[gpui::test]
    async fn test_commit_view_missing_file_has_no_navigation_target(cx: &mut TestAppContext) {
        init_test(cx);
        let (view, cx) =
            open_test_commit_view(Some(RepoPath::new("missing").expect("path")), cx).await;
        view.update_in(cx, |view, window, cx| {
            assert!(view.load_state == DiffLoad::Ready);
            assert!(view.multibuffer.read(cx).is_empty());
            view.move_by_file(1, window, cx);
            assert!(view.current_file(cx).is_none());
        });
    }

    #[gpui::test]
    async fn test_commit_view_keeps_the_file_header_compact_when_resized(cx: &mut TestAppContext) {
        init_test(cx);
        let (view, cx) = open_test_commit_view(None, cx).await;
        for width in [1100., 360.] {
            cx.simulate_resize(gpui::size(px(width), px(400.)));
            cx.update(|window, cx| {
                view.focus_handle(cx).focus(window, cx);
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
            let header = cx.debug_bounds("commit-summary").expect("commit summary");
            let navigation = cx
                .debug_bounds("diff-file-navigation")
                .expect("file navigation");
            let revisions = cx
                .debug_bounds("git-diff-revisions")
                .expect("revision labels");
            assert!(header.size.width <= px(width), "{width} {header:?}");
            assert!(header.size.height <= px(36.));
            assert!(header.contains(&navigation.center()));
            assert!((revisions.top() - header.bottom()).abs() <= px(2.));
            for selector in ["git-diff-side-by-side", "git-diff-unified"] {
                let control = cx.debug_bounds(selector).expect("comparison switch");
                assert!(header.contains(&control.center()) && control.right() <= header.right());
            }
        }
    }

    #[gpui::test]
    async fn test_commit_view_shallow_boundary_offers_history_recovery(cx: &mut TestAppContext) {
        init_test(cx);
        let diff = CommitDiff {
            files: Vec::new(),
            is_shallow_boundary: true,
        };
        let (view, cx) = open_test_comparison(diff, CommitViewOptions::default(), cx).await;
        cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(640.), px(400.)),
            |_, _| view.clone().into_any_element(),
        );
        assert!(cx.debug_bounds("commit-shallow-boundary").is_some());
        assert!(cx.debug_bounds("git-diff-revisions").is_none());
    }

    #[gpui::test]
    async fn test_commit_view_settings_expand_description_and_collapse_files(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let commit_view = settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default();
                    commit_view.expand_description = Some(true);
                    commit_view.expand_files = Some(false);
                })
            });
        });
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 2);
        });
    }

    #[gpui::test]
    async fn test_commit_view_filtered_to_file_ignores_collapse_files(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default()
                        .expand_files = Some(false);
                })
            });
        });
        let file_filter = RepoPath::new("a.txt").expect("valid repository path");
        let (commit_view, cx) = open_test_commit_view(Some(file_filter), cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert_eq!(folded_files(commit_view, cx), 0);
            assert_eq!(commit_view.multibuffer.read(cx).all_buffers().len(), 1);
        });
    }

    #[gpui::test]
    async fn test_build_buffer_resolves_injected_languages(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.add(markdown_lang());
        language_registry.add(Arc::new(markdown_inline_lang()));

        let window = cx.add_window(|_, _| EmptyView);
        let mut async_cx = window
            .update(cx, |_, window, cx| window.to_async(cx))
            .expect("window should be open");

        let text = indoc! {"
            # Title

            Some *emphasized* text.
        "}
        .to_string();
        let blob = Arc::new(GitBlob {
            path: RepoPath::new("notes.md").unwrap(),
            worktree_id: WorktreeId::from_usize(0),
            is_deleted: false,
            is_binary: false,
            display_name: "abc1234 - notes.md".into(),
        }) as Arc<dyn File>;

        let buffer = build_buffer(text, blob, &language_registry, &mut async_cx)
            .await
            .expect("buffer should build");

        cx.run_until_parked();

        buffer.read_with(cx, |buffer, _| {
            let language = buffer.language().expect("buffer should have a language");
            assert_eq!(language.name().as_ref(), "Markdown");

            let layers = buffer
                .snapshot()
                .syntax_layers()
                .map(|layer| layer.language.name().to_string())
                .collect::<Vec<_>>();
            assert!(
                layers.iter().any(|name| name == "Markdown-Inline"),
                "emphasis, links, and fenced code blocks are highlighted by the injected \
                 Markdown-Inline grammar, but the buffer parsed with layers {layers:?}",
            );
        });
    }

    #[gpui::test]
    fn test_git_blob_language_detection_ignores_display_name(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(r#"{"file_types":{"JSONC":["tsconfig*.json"]}}"#, cx)
                .expect("valid file type settings");
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.register_test_language(LanguageConfig {
            name: "JSON".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["json".into(), "flake.lock".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        language_registry.register_test_language(LanguageConfig {
            name: "JSONC".into(),
            ..LanguageConfig::default()
        });

        let languages = cx.update(|cx| {
            [
                ("flake.lock", "abc1234 - flake.lock"),
                ("flake.lock", "flake.lock @ abc1234"),
                ("nix/flake.lock", "abc1234 - flake.lock"),
                ("nix/flake.lock", "flake.lock @ abc1234"),
                ("web/tsconfig.json", "abc1234 - tsconfig.json"),
                ("web/tsconfig.json", "tsconfig.json @ abc1234"),
            ]
            .map(|(path, display_name)| {
                let blob = Arc::new(GitBlob {
                    path: RepoPath::new(path).expect("valid repository path"),
                    worktree_id: WorktreeId::from_usize(0),
                    is_deleted: false,
                    is_binary: false,
                    display_name: display_name.to_string(),
                }) as Arc<dyn File>;
                assert_eq!(blob.file_system_abs_path(cx), None);
                language_registry
                    .language_for_file(&blob, None, cx)
                    .and_then(|id| language_registry.language_name_for_id(id))
                    .map(|name| name.to_string())
            })
        });

        assert_eq!(
            languages.each_ref().map(|name| name.as_deref()),
            [
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSONC"),
                Some("JSONC"),
            ]
        );
    }

    #[gpui::test]
    async fn test_reveal_file_preserves_header_position(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);

            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.txt": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            commit_timestamp: 0,
            author_email: "dino@zed.dev".into(),
            author_name: "dino".into(),
        };

        let make_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let commit_diff = CommitDiff {
            files: vec![make_file("a.txt"), make_file("b.txt"), make_file("c.txt")],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.txt").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.txt").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            // Assert that the `Block::BufferHeader` for b.txt is at the viewport top.
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // Confirm that, even though the revealed file's hunks were
                    // added first to the multibuffer, the final order is
                    // unaffected by this.
                    assert_eq!(
                        display_snapshot
                            .blocks_in_range(DisplayRow(0)..max_display_row)
                            .filter_map(|(_display_row, block)| match block {
                                Block::BufferHeader { excerpt, .. } => {
                                    let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                    let file = buffer.file()?;
                                    Some(file.path().as_unix_str().to_owned())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>(),
                        ["a.txt", "b.txt", "c.txt"]
                    );

                    let (display_row, anchor) = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::BufferHeader { excerpt, .. } => {
                                let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path)
                                    .then_some((display_row, excerpt.start_anchor))
                            }
                            _ => None,
                        })
                        .expect("b.txt should have a file header");

                    // Assert that the editor's scroll is anchored to the buffer
                    // header block for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!((scroll_position.y - display_row.as_f64()).abs() < 0.001);

                    // Assert that the editor's cursor is at the first excerpt
                    // of the revealed file.
                    let selections = editor.selections.all::<language::Point>(&display_snapshot);
                    let selection = selections.first().expect("should have one selection");
                    let expected_point = multi_buffer::ToPoint::to_point(
                        &anchor,
                        display_snapshot.buffer_snapshot(),
                    );
                    assert_eq!(selections.len(), 1);
                    assert_eq!(selection.start, expected_point);
                    assert_eq!(selection.end, expected_point);
                });
            });
        });
    }

    #[gpui::test]
    async fn test_reveal_binary_file_preserves_folded_header_position(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.bin": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            ..Default::default()
        };

        let make_text_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let binary_file = CommitFile {
            path: RepoPath::new("b.bin").expect("should be valid repository path"),
            old_text: Some(String::new()),
            new_text: Some(String::new()),
            is_binary: true,
        };

        let commit_diff = CommitDiff {
            files: vec![
                make_text_file("a.txt"),
                binary_file,
                make_text_file("c.txt"),
            ],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.bin").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.bin").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // A folded buffer is displayed as a `Block::FoldedBuffer`
                    // instead of a `Block::BufferHeader`, so finding one for
                    // the revealed file also confirms that it was folded.
                    let display_row = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::FoldedBuffer { first_excerpt, .. } => {
                                let buffer = first_excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path).then_some(display_row)
                            }
                            _ => None,
                        })
                        .expect("b.bin should be folded");

                    // Confirm that a.txt was inserted before the revealed file,
                    // otherwise the scroll position would trivially match.
                    assert!(display_row > DisplayRow(0));

                    // Assert that the editor's scroll is anchored to the folded
                    // buffer header for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!(
                        (scroll_position.y - display_row.as_f64()).abs() < 0.001,
                        "folded header is at row {}, but the scroll position is {}",
                        display_row.as_f64(),
                        scroll_position.y,
                    );
                });
            });
        });
    }

    fn markdown_inline_lang() -> Language {
        Language::new(
            LanguageConfig {
                name: "Markdown-Inline".into(),
                hidden: true,
                ..LanguageConfig::default()
            },
            Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        )
        .with_highlights_query("(emphasis) @emphasis")
        .unwrap()
    }
}
