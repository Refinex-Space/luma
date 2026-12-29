mod language_picker;
mod modes;
mod outline;
use outline::OutlineHost as _;

mod writing;

use std::any::TypeId;
use std::borrow::Cow;
use std::cmp::min;
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use editor::items::open_resolved_target;
use editor::scroll::Autoscroll;
use editor::{
    Editor, EditorEvent, EditorSettingsScrollbarProxy, MAX_TAB_TITLE_LEN, MultiBufferOffset,
    SelectionEffects,
};
use gpui::{
    Action, AnyElement, App, ClipboardItem, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, Global, ImageSource, InteractiveElement, IntoElement, IsZero, Pixels, Render,
    Resource, RetainAllImageCache, ScrollHandle, SharedString, SharedUri, Subscription, Task,
    WeakEntity, Window, point, px,
};
use language::{Buffer, LanguageRegistry};
use markdown::{
    CodeBlockRenderer, CopyButtonVisibility, Markdown, MarkdownElement, MarkdownFont,
    MarkdownOptions, MarkdownStyle, filter_non_rendered_matches,
};
use project::search::SearchQuery;
use project::trusted_worktrees::TrustedWorktrees;
use project::{Project, ProjectPath, image_store};
use settings::{MarkdownOpenMode, SeedQuerySetting, Settings, update_settings_file};
use theme::{SystemAppearance, Theme, ThemeRegistry};
use theme_settings::ThemeSettings;
use ui::utils::WithRemSize;
use ui::{
    ContextMenu, LinkPreview, ScrollAxes, Scrollbars, WithScrollbar, prelude::*, right_click_menu,
};
use util::{
    ResultExt,
    markdown::{source_position_from_fragment, split_local_url_fragment},
    paths::{PathStyle, PathWithPosition},
    rel_path::RelPath,
};
use workspace::item::{
    Item, ItemBufferKind, ItemHandle, SaveOptions, SerializableItem, TabContentParams,
    WindowItemTransfer,
};
use workspace::notifications::{NotifyResultExt, NotifyTaskExt};
use workspace::path_link::{PathMatching, resolve_open_target};
use workspace::searchable::{
    Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
};
use workspace::{
    ItemId, ItemNavHistory, Pane, SaveIntent, Workspace, WorkspaceId, delete_unloaded_items,
};
use zed_actions::{DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize};

use crate::markdown_preview_settings::MarkdownPreviewSettings;
use crate::{
    CloseAndReturnToEditor, OpenFollowingPreview, OpenPreview, OpenPreviewToTheSide, ScrollDown,
    ScrollDownByItem,
};
use crate::{ScrollPageDown, ScrollPageUp, ScrollToBottom, ScrollToTop, ScrollUp, ScrollUpByItem};

const REPARSE_DEBOUNCE: Duration = Duration::from_millis(200);

fn reset_persisted_font_size(settings: &mut settings::SettingsContent) {
    if let Some(markdown_preview) = settings.markdown_preview.as_mut() {
        markdown_preview.font_size = None;
    }
}

pub struct MarkdownPreviewView {
    outline: outline::Outline,
    workspace: WeakEntity<Workspace>,
    self_handle: WeakEntity<Self>,
    active_editor: Option<EditorState>,
    focus_handle: FocusHandle,
    markdown: Entity<Markdown>,
    _markdown_subscription: Subscription,
    active_source_index: Option<usize>,
    scroll_handle: ScrollHandle,
    show_back_to_top: bool,
    image_cache: Entity<RetainAllImageCache>,
    base_directory: Option<PathBuf>,
    pending_update_task: Option<Task<Result<()>>>,
    writing: writing::WritingState,
    reader_selection: Option<markdown::MarkdownSelection>,
    hovered_url: Option<SharedString>,
    mode: MarkdownPreviewMode,
    /// Search results depend on the parsed markdown, which lags behind the source while a
    /// background parse is in flight. Tracked so matches can be invalidated once it lands.
    markdown_parse_pending: bool,
    nav_history: Option<ItemNavHistory>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MarkdownPreviewMode {
    /// The preview will always show the contents of the provided editor.
    Default,
    /// The preview will "follow" the currently active editor.
    Follow,
}

impl MarkdownPreviewMode {
    // Values 0 and 1 are also read by versions that only distinguish fixed and
    // following previews. Unknown values in those versions reopen a fixed preview.
    fn to_db(self, document: MarkdownOpenMode) -> i64 {
        match (self, document) {
            (Self::Follow, _) => 1,
            (Self::Default, MarkdownOpenMode::Preview) => 0,
            (Self::Default, MarkdownOpenMode::Write) => 2,
            (Self::Default, MarkdownOpenMode::Source) => 3,
        }
    }

    fn from_db(value: i64) -> (Self, MarkdownOpenMode) {
        match value {
            1 => (Self::Follow, MarkdownOpenMode::Preview),
            2 => (Self::Default, MarkdownOpenMode::Write),
            3 => (Self::Default, MarkdownOpenMode::Source),
            _ => (Self::Default, MarkdownOpenMode::Preview),
        }
    }
}

struct EditorState {
    editor: Entity<Editor>,
    _subscription: Subscription,
}

struct MarkdownWindowTransfer {
    owner: WindowItemTransfer,
    source: Option<WindowItemTransfer>,
    mode: MarkdownPreviewMode,
    document_mode: MarkdownOpenMode,
    owns_edits: bool,
    writing_selection: Option<writing::WindowSelection>,
    selection: Range<usize>,
    reader_selection: Option<markdown::MarkdownSelection>,
}

impl MarkdownWindowTransfer {
    fn matches(&self, view: &MarkdownPreviewView, cx: &App) -> bool {
        view.mode == self.mode
            && view.writing.mode() == self.document_mode
            && view.writing.owns_edits == self.owns_edits
            && view.writing.language_picker.is_none()
            && view.markdown.read(cx).window_selection().as_ref() == Some(&self.selection)
            && view.reader_selection == self.reader_selection
            && view
                .writing
                .window_selection(cx)
                .is_ok_and(|selection| selection == self.writing_selection)
            && view
                .active_editor
                .as_ref()
                .is_some_and(|owner| self.owner.matches(&owner.editor, cx))
            && match (&self.source, &view.writing.source) {
                (Some(expected), Some(editor)) => expected.matches(editor, cx),
                (None, None) => true,
                _ => false,
            }
    }

    fn rebuild(
        &self,
        original: &Entity<MarkdownPreviewView>,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<MarkdownPreviewView>> {
        let view = original.read(cx);
        anyhow::ensure!(
            self.matches(view, cx),
            "Markdown changed during window transfer"
        );
        anyhow::ensure!(
            view.workspace != workspace.downgrade()
                && view.workspace.upgrade().is_some()
                && view.active_editor.as_ref().is_some_and(|owner| {
                    owner.editor.read(cx).project() == Some(workspace.read(cx).project())
                })
                && workspace.read(cx).database_id().is_none(),
            "invalid Markdown transfer destination"
        );
        let markdown = view.markdown.clone();
        let scroll_offset = view.scroll_handle.offset();
        let rebuild_editor = |editor: &WindowItemTransfer, window: &mut Window, cx: &mut App| {
            editor
                .rebuild(workspace, window, cx)?
                .downcast::<Editor>()
                .context("missing Markdown editor")
        };
        // A preview may be the only remaining owner of a document, or its
        // canonical editor tab may have been restored in an earlier pane.
        let owner = workspace
            .read(cx)
            .items_of_type::<Editor>(cx)
            .find(|editor| self.owner.matches(editor, cx));
        let owner = match owner {
            Some(editor) => editor,
            None => rebuild_editor(&self.owner, window, cx)?,
        };
        let source = self
            .source
            .as_ref()
            .map(|editor| rebuild_editor(editor, window, cx))
            .transpose()?;
        if let Some(source) = &source {
            outline::install_source_outline(source, window, cx);
        }
        let markdown = markdown.update(cx, |markdown, cx| cx.new(|cx| markdown.for_new_window(cx)));
        let moved = MarkdownPreviewView::with_markdown(
            self.mode,
            owner,
            workspace.downgrade(),
            markdown,
            window,
            cx,
        );
        moved.update(cx, |view, _| {
            view.writing =
                writing::WritingState::new(self.document_mode == MarkdownOpenMode::Write);
            view.writing.source = source;
            view.writing.owns_edits = self.owns_edits;
            view.writing.pending_selection = self.writing_selection.clone();
            view.reader_selection = self.reader_selection.clone();
            view.scroll_handle.set_offset(scroll_offset);
        });
        Ok(moved)
    }
}

#[derive(Default)]
struct SuppressedAutoPreviews(HashSet<EntityId>);

impl Global for SuppressedAutoPreviews {}

#[derive(Clone, Copy, Debug)]
pub enum MarkdownPreviewEvent {
    SourceEditorChanged,
    SourceFileHandleChanged,
    SourceEdited,
    SourceDirtyChanged,
    DocumentModeChanged,
}

enum PreviewLinkTarget {
    Heading(SharedString),
    Position { row: u32, column: u32 },
}

impl MarkdownPreviewView {
    pub fn register(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        cx.default_global::<SuppressedAutoPreviews>();
        let workspace_entity = cx.entity();
        cx.subscribe_in(
            &workspace_entity,
            window,
            |workspace, _, event: &workspace::Event, window, cx| {
                let workspace::Event::ItemAdded { item } = event else {
                    return;
                };
                let Some(editor) = item.downcast::<Editor>() else {
                    return;
                };
                if !editor.read(cx).is_markdown_document(cx) {
                    return;
                }
                let Some(pane) = workspace.pane_for_item_id(item.item_id()) else {
                    return;
                };
                let mode = MarkdownPreviewSettings::get_global(cx).default_mode;
                let keep_source = editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .is_none_or(|buffer| buffer.read(cx).file().is_none())
                    || workspace.is_restoring()
                    || mode == MarkdownOpenMode::Source
                    || cx
                        .global::<SuppressedAutoPreviews>()
                        .0
                        .contains(&item.item_id());
                if keep_source || item.is_dirty(cx) {
                    modes::SourceToolbar::install(&pane, workspace.weak_handle(), window, cx);
                    outline::install_source_outline(&editor, window, cx);
                    if keep_source {
                        return;
                    }
                }
                Self::open_document(workspace, editor, pane, None, window, cx);
            },
        )
        .detach();

        workspace.register_action(|workspace, _: &writing::ToggleWritingMode, window, cx| {
            if let Some(editor) = workspace
                .item_for_action(window, cx)
                .and_then(|item| item.downcast::<Editor>())
                && editor.read(cx).is_markdown_document(cx)
                && !editor.read(cx).read_only(cx)
                && let Some(pane) = workspace.pane_for_item_id(editor.entity_id())
            {
                Self::open_document(
                    workspace,
                    editor,
                    pane,
                    Some(MarkdownOpenMode::Write),
                    window,
                    cx,
                );
            }
        });

        workspace.register_action(|workspace, _: &crate::ShowTableOfContents, window, cx| {
            if let Some(editor) = workspace
                .item_for_action(window, cx)
                .and_then(|item| item.downcast::<Editor>())
            {
                outline::open_source_outline(&editor, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(editor) = item.act_as::<Editor>(cx)
                && editor.read(cx).is_markdown_document(cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(workspace, editor, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_markdown_editor(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, editor, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenFollowingPreview, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_markdown_editor(workspace, cx) {
                // Check if there's already a following preview
                let existing_follow_view_idx = {
                    let active_pane = workspace.active_pane().read(cx);
                    active_pane
                        .items_of_type::<MarkdownPreviewView>()
                        .find(|view| view.read(cx).mode == MarkdownPreviewMode::Follow)
                        .and_then(|view| active_pane.index_for_item(&view))
                };

                if let Some(existing_follow_view_idx) = existing_follow_view_idx {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.activate_item(existing_follow_view_idx, true, true, window, cx);
                    });
                } else {
                    let view = Self::create_following_markdown_view(workspace, editor, window, cx);
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(view.clone()), true, true, None, window, cx)
                    });
                }
                cx.notify();
            }
        });
    }

    fn open_document(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        requested: Option<MarkdownOpenMode>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let id = editor.entity_id();
        let dirty = editor.read(cx).is_dirty(cx);
        // A restored or moved dirty editor retains its own serialization. An explicit
        // mode switch can transfer a file-backed document to the same-buffer view.
        let keep_editor = if requested.is_some() {
            editor.read(cx).active_project_path(cx).is_none()
        } else {
            dirty
        };
        let temporary = pane.read(cx).is_active_preview_item(id);
        let activate = requested.is_some()
            || (workspace.active_pane() == &pane
                && pane
                    .read(cx)
                    .active_item()
                    .is_some_and(|item| item.item_id() == id));
        let focus = requested.is_some() || editor.focus_handle(cx).contains_focused(window, cx);
        let (preview, added) = Self::activate_or_add_preview(
            workspace,
            editor,
            pane.clone(),
            activate,
            focus,
            window,
            cx,
        );
        if !keep_editor {
            pane.update(cx, |pane, cx| {
                if temporary {
                    pane.replace_preview_item_id(preview.entity_id(), window, cx);
                } else {
                    pane.remove_item(id, false, false, window, cx);
                }
            });
        }
        preview.update(cx, |view, cx| {
            // Claim the file only after removing the original tab. Pane deduplicates
            // singleton items by entry ID and would otherwise discard the new view.
            if !keep_editor {
                view.writing.owns_edits = true;
            }
            if let Some(mode) = requested {
                view.set_document_mode(mode, window, cx);
                if dirty {
                    cx.emit(MarkdownPreviewEvent::SourceDirtyChanged);
                }
            } else if added
                && MarkdownPreviewSettings::get_global(cx).default_mode == MarkdownOpenMode::Write
            {
                view.apply_document_mode(MarkdownOpenMode::Write, window, cx);
            }
        });
    }

    pub fn open_preview_in_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let (view, _) =
            Self::activate_or_add_preview(workspace, editor, pane, true, true, window, cx);
        view.update(cx, |view, cx| {
            view.set_document_mode(MarkdownOpenMode::Preview, window, cx)
        });
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        let (view, _) =
            Self::activate_or_add_preview(workspace, editor, target_pane, false, false, window, cx);
        view.update(cx, |view, cx| {
            view.set_document_mode(MarkdownOpenMode::Preview, window, cx)
        });
        if !origin_pane.read(cx).has_focus(window, cx) {
            origin_pane.update(cx, |pane, cx| pane.focus_active_item(window, cx));
        }
    }

    fn activate_or_add_preview(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        activate: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> (Entity<MarkdownPreviewView>, bool) {
        let existing_view =
            Self::find_existing_independent_preview_item_idx(pane.read(cx), &editor, cx);
        let added = existing_view.is_none();
        let view = if let Some((existing_view, existing_view_idx)) = existing_view {
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_view_idx, activate, focus, window, cx);
            });
            existing_view
        } else {
            let view = Self::create_markdown_view(workspace, editor, window, cx);
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view.clone()), activate, focus, None, window, cx)
            });
            view
        };
        cx.notify();
        (view, added)
    }

    fn find_existing_independent_preview_item_idx(
        pane: &Pane,
        editor: &Entity<Editor>,
        cx: &App,
    ) -> Option<(Entity<MarkdownPreviewView>, usize)> {
        let target_buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        let view = pane.items_of_type::<MarkdownPreviewView>().find(|view| {
            // Only look for independent (Default mode) previews, not Follow previews.
            // Match by buffer entity rather than editor entity so the lookup survives
            // workspace restoration, where the preview's bound editor may differ from
            // the editor the user is currently invoking the action on even though both
            // wrap the same source buffer.
            view.read(cx).mode == MarkdownPreviewMode::Default
                && view.read(cx).is_previewing(&target_buffer, cx)
        })?;
        let index = pane.index_for_item(&view)?;
        Some((view, index))
    }

    fn is_previewing(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.active_editor.as_ref().is_some_and(|state| {
            state
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .as_ref()
                == Some(buffer)
        })
    }

    pub fn resolve_active_item_as_markdown_editor(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<Editor>> {
        if let Some(editor) = workspace
            .active_item(cx)
            .and_then(|item| item.act_as::<Editor>(cx))
            && editor.read(cx).is_markdown_document(cx)
        {
            return Some(editor);
        }
        None
    }

    pub fn create_markdown_view(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<MarkdownPreviewView> {
        let language_registry = workspace.project().read(cx).languages().clone();
        let workspace_handle = workspace.weak_handle();
        MarkdownPreviewView::new(
            MarkdownPreviewMode::Default,
            editor,
            workspace_handle,
            language_registry,
            window,
            cx,
        )
    }

    fn create_following_markdown_view(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<MarkdownPreviewView> {
        let language_registry = workspace.project().read(cx).languages().clone();
        let workspace_handle = workspace.weak_handle();
        MarkdownPreviewView::new(
            MarkdownPreviewMode::Follow,
            editor,
            workspace_handle,
            language_registry,
            window,
            cx,
        )
    }

    pub fn new(
        mode: MarkdownPreviewMode,
        active_editor: Entity<Editor>,
        workspace: WeakEntity<Workspace>,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                SharedString::default(),
                Some(language_registry),
                None,
                MarkdownOptions {
                    parse_html: true,
                    document_extensions: true,
                    render_mermaid_diagrams: true,
                    parse_heading_slugs: true,
                    render_metadata_blocks: true,
                    ..Default::default()
                },
                cx,
            )
        });
        Self::with_markdown(mode, active_editor, workspace, markdown, window, cx)
    }

    fn with_markdown(
        mode: MarkdownPreviewMode,
        active_editor: Entity<Editor>,
        workspace: WeakEntity<Workspace>,
        markdown: Entity<Markdown>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let mut this = Self {
                outline: outline::Outline::new(window, cx),
                active_editor: None,
                focus_handle: cx.focus_handle(),
                workspace: workspace.clone(),
                self_handle: cx.weak_entity(),
                _markdown_subscription: cx.observe_in(
                    &markdown,
                    window,
                    |this: &mut Self, markdown: Entity<Markdown>, window, cx| {
                        this.release_hidden_code_editor(window, cx);
                        let is_parsing = markdown.read(cx).is_parsing();
                        if this.markdown_parse_pending && !is_parsing {
                            this.refresh_writing_decorations(window, cx);
                            cx.notify();
                            cx.emit(SearchEvent::MatchesInvalidated);
                        }
                        this.markdown_parse_pending = is_parsing;
                    },
                ),
                markdown,
                active_source_index: None,
                scroll_handle: ScrollHandle::new(),
                show_back_to_top: false,
                image_cache: RetainAllImageCache::new(cx),
                base_directory: None,
                pending_update_task: None,
                reader_selection: None,
                writing: writing::WritingState::new(false),
                hovered_url: None,
                mode,
                markdown_parse_pending: false,
                nav_history: None,
            };

            this.set_editor(active_editor, window, cx);

            match mode {
                MarkdownPreviewMode::Follow => {
                    if let Some(workspace) = &workspace.upgrade() {
                        cx.observe_in(workspace, window, |this, workspace, window, cx| {
                            let item = workspace.read(cx).active_item(cx);
                            this.workspace_updated(item, window, cx);
                        })
                        .detach();
                    } else {
                        log::error!("Failed to listen to workspace updates");
                    }
                }
                MarkdownPreviewMode::Default => {
                    // After workspace restoration the bound editor may be an orphan that
                    // wraps the right buffer but isn't the canonical Editor instance in
                    // any pane. Re-binding to the workspace's editor for our buffer is
                    // what restores cursor-driven scroll sync — `SelectionsChanged` only
                    // fires from the editor the user actually interacts with.
                    //
                    // Subscribing to `workspace::Event` (rather than `observe`) keeps the
                    // rebind check off the cursor-move hot path; `observe` would fire on
                    // every workspace `cx.notify`.
                    if let Some(workspace) = &workspace.upgrade() {
                        cx.subscribe_in(workspace, window, Self::on_workspace_event)
                            .detach();
                    }
                }
            }

            this
        })
    }

    fn workspace_updated(
        &mut self,
        active_item: Option<Box<dyn ItemHandle>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = active_item
            && item.item_id() != cx.entity_id()
            && let Some(editor) = item.act_as::<Editor>(cx)
            && editor.read(cx).is_markdown_document(cx)
        {
            self.set_editor(editor, window, cx);
        }
    }

    pub fn is_markdown_path(path: impl AsRef<Path>, languages: &Arc<LanguageRegistry>) -> bool {
        languages
            .language_for_file_path(path.as_ref())
            .is_some_and(|language_id| {
                languages
                    .available_language_for_name("Markdown")
                    .is_some_and(|markdown| markdown.id() == language_id)
            })
    }

    pub fn open_for_project_path(
        project_path: ProjectPath,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let open_buffer = workspace
            .project()
            .update(cx, |project, cx| project.open_buffer(project_path, cx));

        cx.spawn_in(window, async move |workspace, mut cx| {
            let Some(buffer) = open_buffer
                .await
                .notify_workspace_async_err(workspace.clone(), &mut cx)
            else {
                return;
            };
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let project = workspace.project().clone();
                    let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                    let pane = workspace.active_pane().clone();
                    Self::open_preview_in_pane(workspace, editor, pane, window, cx);
                })
                .log_err();
        })
        .detach();
    }

    fn set_editor(&mut self, editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = &self.active_editor
            && active.editor == editor
        {
            return;
        }

        let same_buffer = self.active_editor.as_ref().is_some_and(|state| {
            state.editor.read(cx).buffer().read(cx).as_singleton()
                == editor.read(cx).buffer().read(cx).as_singleton()
        });
        if !same_buffer {
            self.reader_selection = None;
            self.set_outline_open(false, cx);
            self.writing.reset_document();
        }
        let had_active_editor = self.active_editor.is_some();
        let subscription = cx.subscribe_in(
            &editor,
            window,
            |this, editor, event: &EditorEvent, window, cx| {
                match event {
                    EditorEvent::Edited { .. }
                    | EditorEvent::BufferEdited { .. }
                    | EditorEvent::DirtyChanged
                    | EditorEvent::BuffersEdited { .. } => {
                        if matches!(event, EditorEvent::DirtyChanged) {
                            cx.emit(MarkdownPreviewEvent::SourceDirtyChanged);
                        } else if this.writing.owns_edits {
                            cx.emit(MarkdownPreviewEvent::SourceEdited);
                        }
                        this.update_markdown_from_active_editor(true, false, window, cx);
                    }
                    EditorEvent::CapabilityChanged => {
                        this.enforce_read_only(window, cx);
                        let read_only = editor.read(cx).read_only(cx);
                        for writer in this.writing.editor.iter().chain(this.writing.source.iter()) {
                            writer.update(cx, |writer, cx| {
                                writer.set_read_only(read_only);
                                cx.notify();
                            });
                        }
                        cx.notify();
                    }
                    EditorEvent::FileHandleChanged => {
                        this.base_directory =
                            Self::get_folder_for_active_editor(editor.read(cx), cx);
                        this.update_markdown_from_active_editor(false, false, window, cx);
                        cx.emit(MarkdownPreviewEvent::SourceFileHandleChanged);
                    }
                    EditorEvent::SelectionsChanged { .. } => {
                        let (selection_start, editor_is_focused) =
                            editor.update(cx, |editor, cx| {
                                let index = Self::selected_source_index(editor, cx);
                                let focused = editor.focus_handle(cx).is_focused(window);
                                (index, focused)
                            });
                        if let Some(selection_start) = selection_start {
                            let reveal = editor_is_focused || this.focus_handle.is_focused(window);
                            this.sync_preview_to_source_index(selection_start, reveal, cx);
                            cx.notify();
                        }
                    }
                    _ => {}
                };
            },
        );

        self.base_directory = Self::get_folder_for_active_editor(editor.read(cx), cx);
        self.hovered_url = None;
        self.active_editor = Some(EditorState {
            editor,
            _subscription: subscription,
        });
        self.enforce_read_only(window, cx);
        // A transferred preview has its own viewport, independent of the
        // source editor's last cursor position.
        let reveal_selection = !self.markdown.read(cx).options().defer_parsing;
        self.update_markdown_from_active_editor(false, reveal_selection, window, cx);
        if had_active_editor {
            cx.emit(MarkdownPreviewEvent::SourceEditorChanged);
        }
    }

    fn on_workspace_event(
        &mut self,
        workspace: &Entity<Workspace>,
        event: &workspace::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            event,
            workspace::Event::ItemAdded { .. } | workspace::Event::ItemRemoved { .. }
        ) {
            return;
        }
        let candidate = self.find_canonical_editor(workspace.read(cx), cx);
        if let Some(editor) = candidate
            && self
                .active_editor
                .as_ref()
                .is_none_or(|s| s.editor != editor)
        {
            self.set_editor(editor, window, cx);
        }
    }

    fn find_canonical_editor(&self, workspace: &Workspace, cx: &App) -> Option<Entity<Editor>> {
        let current = self.active_editor.as_ref()?.editor.clone();
        let our_buffer = current.read(cx).buffer().read(cx).as_singleton()?;
        let mut fallback = None;
        for editor in workspace.items_of_type::<Editor>(cx) {
            if editor.read(cx).buffer().read(cx).as_singleton().as_ref() != Some(&our_buffer) {
                continue;
            }
            if editor == current {
                return Some(current);
            }
            fallback.get_or_insert(editor);
        }
        fallback
    }

    fn update_markdown_from_active_editor(
        &mut self,
        wait_for_debounce: bool,
        should_reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = &self.active_editor {
            // if there is already a task to update the ui and the current task is also debounced (not high priority), do nothing
            if wait_for_debounce && self.pending_update_task.is_some() {
                return;
            }
            self.pending_update_task = Some(self.schedule_markdown_update(
                wait_for_debounce,
                should_reveal,
                state.editor.clone(),
                window,
                cx,
            ));
        }
    }

    fn schedule_markdown_update(
        &mut self,
        wait_for_debounce: bool,
        should_reveal_selection: bool,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        cx.spawn_in(window, async move |view, cx| {
            if wait_for_debounce {
                // Wait for the user to stop typing
                cx.background_executor().timer(REPARSE_DEBOUNCE).await;
            }

            let update = view.update(cx, |view, cx| {
                let is_active_editor = view
                    .active_editor
                    .as_ref()
                    .is_some_and(|active_editor| active_editor.editor == editor);
                if !is_active_editor {
                    return None;
                }

                editor.update(cx, |editor, cx| {
                    let snapshot = editor
                        .buffer()
                        .read(cx)
                        .as_singleton()?
                        .read(cx)
                        .text_snapshot();
                    let contents: SharedString = snapshot.as_rope().to_string().into();
                    let selection_start = Self::selected_source_index(editor, cx)?;
                    Some((contents, selection_start, snapshot))
                })
            })?;

            view.update(cx, move |view, cx| {
                if let Some((contents, selection_start, snapshot)) = update {
                    view.writing.remember_snapshot(
                        &view.markdown.read(cx).parsed_markdown_snapshot(),
                        contents.clone(),
                        snapshot,
                    );
                    view.hovered_url = None;
                    if view.markdown.read(cx).source() != &contents {
                        view.reader_selection = None;
                    }
                    view.markdown.update(cx, |markdown, cx| {
                        markdown.reset(contents, cx);
                    });
                    view.markdown_parse_pending = view.markdown.read(cx).is_parsing();
                    view.sync_preview_to_source_index(selection_start, should_reveal_selection, cx);
                    cx.emit(SearchEvent::MatchesInvalidated);
                }
                view.pending_update_task = None;
                cx.notify();
            })
        })
    }

    fn transfer_state(&self, cx: &App) -> Option<MarkdownWindowTransfer> {
        let editor = &self.active_editor.as_ref()?.editor;
        let markdown = self.markdown.read(cx);
        if self.writing.language_picker.is_some()
            || editor.read(cx).buffer().read(cx).as_singleton().is_none()
            || (markdown.has_selection()
                && !self.matches_source(&markdown.parsed_markdown_snapshot(), cx))
        {
            return None;
        }
        let source = match &self.writing.source {
            Some(source) => Some(source.window_transfer(cx)?),
            None => None,
        };
        Some(MarkdownWindowTransfer {
            owner: editor.window_transfer(cx)?,
            source,
            mode: self.mode,
            document_mode: self.writing.mode(),
            owns_edits: self.writing.owns_edits,
            writing_selection: self.writing.window_selection(cx).ok()?,
            selection: markdown.window_selection()?,
            reader_selection: self.reader_selection.clone(),
        })
    }

    fn selected_source_index(editor: &Editor, cx: &mut App) -> Option<usize> {
        let display_snapshot = editor.display_snapshot(cx);
        let source_offset = editor
            .selections
            .last::<MultiBufferOffset>(&display_snapshot)
            .range()
            .start;
        let buffer = editor.buffer().read(cx).as_singleton()?;
        let buffer_id = buffer.read(cx).remote_id();
        let (buffer_snapshot, buffer_offset) = display_snapshot
            .buffer_snapshot()
            .point_to_buffer_offset(source_offset)?;

        if buffer_snapshot.remote_id() == buffer_id {
            Some(buffer_offset.0)
        } else {
            None
        }
    }

    fn sync_preview_to_source_index(
        &mut self,
        source_index: usize,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        self.active_source_index = Some(source_index);
        if reveal {
            self.markdown.update(cx, |markdown, cx| {
                markdown.request_autoscroll_to_source_index(source_index, cx);
            });
        }
    }

    fn navigate_to_link_target(
        &mut self,
        target: Option<PreviewLinkTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            None => {}
            Some(PreviewLinkTarget::Heading(slug)) => {
                self.markdown.update(cx, |markdown, cx| {
                    markdown.scroll_to_heading_when_parsed(slug, cx);
                });
            }
            Some(PreviewLinkTarget::Position { row, column }) => {
                let Some(editor) = self
                    .active_editor
                    .as_ref()
                    .map(|state| state.editor.clone())
                else {
                    return;
                };
                let Some(source_index) =
                    editor
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .as_singleton()
                        .map(|buffer| {
                            let snapshot = buffer.read(cx).snapshot();
                            let point = snapshot.point_from_external_input(row, column);
                            snapshot.point_to_offset(point)
                        })
                else {
                    return;
                };
                Self::change_selection_to_source_index(&editor, source_index, false, window, cx);
                self.sync_preview_to_source_index(source_index, true, cx);
            }
        }
    }

    fn change_selection_to_source_index(
        editor: &Entity<Editor>,
        source_index: usize,
        move_focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        editor.update(cx, |editor, cx| {
            let selection = MultiBufferOffset(source_index)..MultiBufferOffset(source_index);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges(vec![selection]),
            );
            if move_focus {
                window.focus(&editor.focus_handle(cx), cx);
            }
        });
    }

    /// The absolute path of the file that is currently being previewed.
    fn get_folder_for_active_editor(editor: &Editor, cx: &App) -> Option<PathBuf> {
        let file = editor.file_at(MultiBufferOffset(0), cx)?;
        let project_path = ProjectPath::from_file(file.as_ref(), cx);
        let absolute_path = editor
            .project()
            .and_then(|project| project.read(cx).absolute_path(&project_path, cx))
            .or_else(|| file.as_local().map(|file| file.abs_path(cx)))?;
        absolute_path.parent().map(Path::to_path_buf)
    }

    fn project_path_for_active_editor(editor: &Editor, cx: &App) -> Option<ProjectPath> {
        let file = editor.file_at(MultiBufferOffset(0), cx)?;
        Some(ProjectPath::from_file(file.as_ref(), cx))
    }

    fn line_scroll_amount(&self, cx: &App) -> Pixels {
        let settings = ThemeSettings::get_global(cx);
        settings.markdown_preview_font_size(cx) * settings.buffer_line_height.value()
    }

    fn increase_font_size(
        &mut self,
        action: &IncreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.adjust_font_size(action.persist, px(1.0), cx);
    }

    fn decrease_font_size(
        &mut self,
        action: &DecreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.adjust_font_size(action.persist, px(-1.0), cx);
    }

    fn adjust_font_size(&mut self, persist: bool, delta: Pixels, cx: &mut Context<Self>) {
        if persist {
            let Ok(fs) = self
                .workspace
                .read_with(cx, |workspace, _| workspace.app_state().fs.clone())
            else {
                return;
            };
            update_settings_file(fs, cx, move |settings, cx| {
                let size = ThemeSettings::get_global(cx).markdown_preview_font_size(cx) + delta;
                settings.markdown_preview.get_or_insert_default().font_size =
                    Some(f32::from(theme_settings::clamp_font_size(size)).into());
            });
        } else {
            theme_settings::adjust_markdown_preview_font_size(cx, |size| size + delta);
        }
    }

    fn reset_font_size(
        &mut self,
        action: &ResetBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.persist {
            let Ok(fs) = self
                .workspace
                .read_with(cx, |workspace, _| workspace.app_state().fs.clone())
            else {
                return;
            };
            update_settings_file(fs, cx, move |settings, _| {
                reset_persisted_font_size(settings);
            });
        } else {
            theme_settings::reset_markdown_preview_font_size(cx);
        }
    }

    fn scroll_by_amount(&self, distance: Pixels) {
        let offset = self.scroll_handle.offset();
        self.scroll_handle
            .set_offset(point(offset.x, offset.y - distance));
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _window: &mut Window, cx: &mut Context<Self>) {
        let viewport_height = self.scroll_handle.bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }

        self.scroll_by_amount(-viewport_height);
        cx.notify();
    }

    fn scroll_page_down(
        &mut self,
        _: &ScrollPageDown,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport_height = self.scroll_handle.bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }

        self.scroll_by_amount(viewport_height);
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bounds) = self
            .scroll_handle
            .bounds_for_item(self.scroll_handle.top_item())
        {
            let item_height = bounds.size.height;
            // Scroll no more than the rough equivalent of a large headline
            let max_height = window.rem_size() * 2;
            let scroll_height = min(item_height, max_height);
            self.scroll_by_amount(-scroll_height);
        } else {
            let scroll_height = self.line_scroll_amount(cx);
            if !scroll_height.is_zero() {
                self.scroll_by_amount(-scroll_height);
            }
        }
        cx.notify();
    }

    fn scroll_down(&mut self, _: &ScrollDown, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bounds) = self
            .scroll_handle
            .bounds_for_item(self.scroll_handle.top_item())
        {
            let item_height = bounds.size.height;
            // Scroll no more than the rough equivalent of a large headline
            let max_height = window.rem_size() * 2;
            let scroll_height = min(item_height, max_height);
            self.scroll_by_amount(scroll_height);
        } else {
            let scroll_height = self.line_scroll_amount(cx);
            if !scroll_height.is_zero() {
                self.scroll_by_amount(scroll_height);
            }
        }
        cx.notify();
    }

    fn scroll_up_by_item(
        &mut self,
        _: &ScrollUpByItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(bounds) = self
            .scroll_handle
            .bounds_for_item(self.scroll_handle.top_item())
        {
            self.scroll_by_amount(-bounds.size.height);
        }
        cx.notify();
    }

    fn scroll_down_by_item(
        &mut self,
        _: &ScrollDownByItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(bounds) = self
            .scroll_handle
            .bounds_for_item(self.scroll_handle.top_item())
        {
            self.scroll_by_amount(bounds.size.height);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _window: &mut Window, cx: &mut Context<Self>) {
        self.scroll_handle.set_offset(Default::default());
        cx.notify();
    }

    fn scroll_to_bottom(
        &mut self,
        _: &ScrollToBottom,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn add_source_editor(
        workspace: &mut Workspace,
        pane: &Entity<Pane>,
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        // Explicit source tabs must remain source tabs when reordered or moved across panes.
        let id = editor.entity_id();
        if cx.global_mut::<SuppressedAutoPreviews>().0.insert(id) {
            App::observe_release(cx, editor, move |_, cx| {
                cx.global_mut::<SuppressedAutoPreviews>().0.remove(&id);
            })
            .detach();
        }
        workspace.add_item(
            pane.clone(),
            Box::new(editor.clone()),
            None,
            true,
            true,
            window,
            cx,
        );
    }

    fn close_and_return_to_editor(
        &mut self,
        _: &CloseAndReturnToEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone())
        else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        self.set_document_mode(MarkdownOpenMode::Preview, window, cx);
        let preview_id = cx.entity_id();
        let view = cx.weak_entity();

        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let Some(pane) = workspace.pane_for_item_id(preview_id) else {
                    return;
                };
                if !workspace.activate_item(&editor, true, true, window, cx) {
                    let Some(view) = view.upgrade() else { return };
                    let owned =
                        view.update(cx, |view, _| std::mem::take(&mut view.writing.owns_edits));
                    Self::add_source_editor(workspace, &pane, &editor, window, cx);
                    if pane.read(cx).index_for_item(&editor).is_none() {
                        view.update(cx, |view, cx| {
                            view.writing.owns_edits = owned;
                            cx.notify();
                        });
                        return;
                    }
                }

                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(preview_id, SaveIntent::Skip, window, cx)
                })
                .detach_and_log_err(cx);
            });
        });
    }

    /// Returns the theme chosen in `markdown_preview.theme`, or falls back to
    /// the active theme when unset or missing.
    fn resolve_preview_theme(&self, cx: &App) -> Arc<Theme> {
        let theme_settings = ThemeSettings::get_global(cx);
        theme_settings
            .markdown_preview_theme
            .as_ref()
            .and_then(|theme_selection| {
                let theme_name = theme_selection.name(SystemAppearance::global(cx).0);
                ThemeRegistry::global(cx).get(&theme_name.0).ok()
            })
            .unwrap_or_else(|| cx.theme().clone())
    }

    fn matches_source(&self, parsed: &markdown::ParsedMarkdown, cx: &App) -> bool {
        let Some(snapshot) = self.writing.snapshot(parsed) else {
            return false;
        };
        self.active_editor
            .as_ref()
            .and_then(|state| state.editor.read(cx).buffer().read(cx).as_singleton())
            .is_some_and(|buffer| {
                let buffer = buffer.read(cx);
                buffer.remote_id() == snapshot.remote_id()
                    && buffer.version() == *snapshot.version()
            })
    }

    fn may_resolve_images(
        &self,
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> bool {
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            return false;
        };
        let Some(buffer) = self
            .active_editor
            .as_ref()
            .and_then(|state| state.editor.read(cx).buffer().read(cx).as_singleton())
        else {
            return false;
        };
        if snapshot.remote_id() != buffer.read(cx).remote_id() {
            return false;
        }
        let store = project.read(cx).worktree_store();
        TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
            trust.update(cx, |trust, cx| {
                trust.can_trust(&store, path.worktree_id, cx)
            })
        })
    }

    fn render_markdown_element(
        &self,
        theme: &Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MarkdownElement {
        let active_editor = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone());
        let source_project_path = active_editor
            .as_ref()
            .and_then(|editor| Self::project_path_for_active_editor(editor.read(cx), cx));

        let project = active_editor
            .as_ref()
            .and_then(|editor| editor.read(cx).project().cloned());
        let may_resolve_images = project
            .as_ref()
            .zip(source_project_path.as_ref())
            .is_some_and(|(project, path)| self.may_resolve_images(project, path, cx));
        let workspace_directory = project
            .as_ref()
            .zip(source_project_path.as_ref())
            .and_then(|(project, path)| project.read(cx).worktree_for_id(path.worktree_id, cx))
            .map(|tree| tree.read(cx).abs_path().to_path_buf());

        let markdown_style =
            MarkdownStyle::themed_with_overrides(MarkdownFont::Preview, theme, window, cx);

        let mut markdown_element = MarkdownElement::new(self.markdown.clone(), markdown_style)
            .with_document_code_cards()
            .input_focus_handle(self.focus_handle.clone())
            .code_block_renderer(CodeBlockRenderer::Default {
                copy_button_visibility: CopyButtonVisibility::VisibleOnHover,
                wrap_button_visibility: markdown::WrapButtonVisibility::VisibleOnHover,
                border: false,
            })
            .scroll_handle(self.scroll_handle.clone())
            .on_viewport_anchor({
                let view = cx.weak_entity();
                move |offset, _, cx| {
                    let Some(handle) = view.upgrade() else { return };
                    let preview = handle.read(cx);
                    let headings = &preview.outline.headings;
                    let active = headings
                        .partition_point(|heading| heading.source_offset <= offset)
                        .saturating_sub(1);
                    let size = preview.scroll_handle.bounds().size;
                    let show_back_to_top = preview.scroll_handle.offset().y < -px(48.);
                    if preview.outline.active != active
                        || preview.outline.viewport != size
                        || preview.show_back_to_top != show_back_to_top
                    {
                        let view = view.clone();
                        cx.defer(move |cx| {
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |view, cx| {
                                    view.show_back_to_top = show_back_to_top;
                                    view.outline.active = active;
                                    view.outline.viewport = size;
                                    cx.notify();
                                });
                            }
                        });
                    }
                }
            })
            .image_resolver({
                let base_directory = self.base_directory.clone();
                move |dest_url, cx| {
                    if !may_resolve_images {
                        return None;
                    }
                    resolve_preview_image(
                        dest_url,
                        base_directory.as_deref(),
                        workspace_directory.as_deref(),
                        project.as_ref(),
                        source_project_path.as_ref(),
                        PathStyle::local(),
                        cx,
                    )
                }
            })
            .on_image_click({
                let workspace = self.workspace.clone();
                move |source, title, window, cx| {
                    workspace::ImageInspector::open(&workspace, source, title, window, cx);
                }
            })
            .on_url_click({
                let view_handle = cx.entity().downgrade();
                let workspace = self.workspace.clone();
                let base_directory = self.base_directory.clone();
                move |url, window, cx| {
                    handle_url_click(
                        url,
                        &view_handle,
                        base_directory.clone(),
                        &workspace,
                        window,
                        cx,
                    );
                }
            })
            .on_url_hover({
                let view_handle = cx.entity().downgrade();
                move |hovered_url, _window, cx| {
                    view_handle
                        .update(cx, |view, cx| {
                            if view.hovered_url != hovered_url {
                                view.hovered_url = hovered_url;
                                cx.notify();
                            }
                        })
                        .log_err();
                }
            });

        if MarkdownPreviewSettings::get_global(cx).show_selection_toolbar && !self.writing.enabled {
            let view = cx.weak_entity();
            markdown_element = markdown_element.on_selection_finished(move |selection, cx| {
                view.update(cx, |view, cx| {
                    view.reader_selection = selection;
                    cx.notify();
                })
                .log_err();
            });
            if let Some(toolbar) = self.render_reader_selection(cx) {
                markdown_element = markdown_element.selection_toolbar(toolbar);
            }
        }
        if let Some(active_editor) = active_editor {
            markdown_element = self.render_writing_block(markdown_element, cx);
            if self.writing.enabled && !active_editor.read(cx).read_only(cx) {
                let source = active_editor.downgrade();
                let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
                let view = cx.weak_entity();
                let formula_document = parsed.clone();
                markdown_element =
                    markdown_element.on_formula_edit(move |range, display, window, cx| {
                        view.update(cx, |view, cx| {
                            view.edit_formula(range, display, &formula_document, window, cx);
                        })
                        .log_err();
                    });
                let selection_host = cx.weak_entity();
                let drag_source = source.clone();
                let drag_snapshot = parsed.clone();
                markdown_element = markdown_element
                    .on_move_table_axis(move |from, to, axis, window, cx| {
                        let Some(editor) = drag_source.upgrade() else {
                            return;
                        };
                        if editor.read(cx).text(cx) == drag_snapshot.source.as_ref() {
                            editor.update(cx, |editor, cx| {
                                editor.move_markdown_table_axis(from, to, axis, window, cx)
                            });
                        }
                    })
                    .table_menu(move |offset, axis, window, cx| {
                        let editor = source.upgrade()?;
                        if editor.read(cx).text(cx) != parsed.source.as_ref() {
                            return None;
                        }
                        editor.update(cx, |editor, cx| {
                            let host = selection_host.clone();
                            editor.markdown_table_axis_menu(
                                offset,
                                axis,
                                move |selection, window, cx| {
                                    if let Some(host) = host.upgrade() {
                                        host.update(cx, |view, cx| {
                                            view.reveal_source_selection(selection, window, cx)
                                        });
                                    }
                                },
                                window,
                                cx,
                            )
                        })
                    });
            }
            let edit_click = self.writing.enabled && !active_editor.read(cx).read_only(cx);
            let writing_view = cx.weak_entity();
            let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
            if edit_click {
                let view = writing_view.clone();
                let parsed = parsed.clone();
                markdown_element =
                    markdown_element.on_edit_code_language(move |range, window, cx| {
                        view.update(cx, |view, cx| {
                            view.open_language_picker(range, &parsed, window, cx);
                        })
                        .log_err();
                    });
                if let Some((range, picker)) = self.render_language_picker(window, cx) {
                    markdown_element = markdown_element.editing_language(range, picker);
                }
            }
            if edit_click {
                let view = writing_view.clone();
                let parsed = parsed.clone();
                markdown_element =
                    markdown_element.on_edit_empty_cell(move |offset, window, cx| {
                        view.update(cx, |view, cx| view.edit_block(offset, &parsed, window, cx))
                            .log_err();
                    });
            }
            let checkbox_snapshot = parsed.clone();
            let view_handle = cx.entity().downgrade();
            markdown_element = markdown_element
                .on_source_selection(move |range, window, cx| {
                    if !edit_click && range.start != range.end {
                        return;
                    }
                    let view = writing_view.clone();
                    let parsed = parsed.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(view) = view.upgrade() {
                            view.update(cx, |view, cx| {
                                if !view.matches_source(&parsed, cx) {
                                    return;
                                }
                                if edit_click {
                                    view.edit_selection(range, &parsed, window, cx);
                                } else if let Some(state) = &view.active_editor {
                                    Self::change_selection_to_source_index(
                                        &state.editor,
                                        range.start,
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        }
                    });
                })
                .on_checkbox_toggle(move |source_range, new_checked, window, cx| {
                    if let Some(view) = view_handle.upgrade() {
                        view.update(cx, |view, cx| {
                            view.toggle_task(
                                &checkbox_snapshot,
                                source_range,
                                new_checked,
                                window,
                                cx,
                            );
                        });
                    }
                });
        }

        markdown_element
    }

    fn document_context_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ContextMenu>> {
        let source = self.active_editor.as_ref()?.editor.clone();
        let writer_range = self.writing.active_editor().and_then(|writer| {
            writer.update(cx, |editor, cx| {
                editor.markdown_context_range(window.mouse_position(), cx)
            })
        });
        let snapshot = source.read(cx).buffer().read(cx).snapshot(cx);
        let buffer = snapshot.as_singleton()?;
        let target = if let Some(range) = writer_range {
            let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
            let markdown = (!range.is_empty()
                && self.matches_source(&parsed, cx)
                && range.end <= parsed.source().len())
            .then(|| {
                parsed
                    .rebalanced_markdown_for_selection(range.clone())
                    .into()
            });
            markdown::MarkdownMenuTarget {
                range,
                markdown,
                ..Default::default()
            }
        } else {
            let markdown = self.markdown.read(cx);
            let parsed = self
                .writing
                .snapshot(&markdown.parsed_markdown_snapshot())?;
            if parsed.remote_id() != buffer.remote_id() || parsed.version() != buffer.version() {
                return None;
            }
            markdown.context_menu_target()
        };
        if target.range.end > buffer.len() {
            return None;
        }
        self.reader_selection = None;
        if self.mode == MarkdownPreviewMode::Default && !source.read(cx).read_only(cx) {
            self.writing.owns_edits = true;
        }
        cx.notify();
        let view = cx.weak_entity();
        let selection = snapshot.anchor_before(MultiBufferOffset(target.range.start))
            ..snapshot.anchor_after(MultiBufferOffset(target.range.end));
        let menu = source.update(cx, |editor, cx| {
            editor.rendered_markdown_menu(
                target,
                move |action, window, cx| {
                    let selection = selection.clone();
                    let view = view.clone();
                    // Dismiss the menu before transferring focus to the source editor.
                    window.defer(cx, move |window, cx| {
                        view.update(cx, |view, cx| {
                            view.dispatch_source_action(selection, action, window, cx);
                        })
                        .log_err();
                    });
                },
                window,
                cx,
            )
        });
        if let Some(writer) = self.writing.active_editor() {
            writer.update(cx, |editor, cx| {
                editor.track_markdown_document_menu(&menu, cx)
            });
        }
        Some(menu)
    }

    fn dispatch_source_action(
        &mut self,
        selection: Range<editor::Anchor>,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use editor::ToOffset as _;
        let Some(state) = &self.active_editor else {
            return;
        };
        let snapshot = state.editor.read(cx).buffer().read(cx).snapshot(cx);
        if !snapshot.can_resolve(&selection.start) || !snapshot.can_resolve(&selection.end) {
            return;
        }
        let range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);
        let dispatch = move |editor: Entity<Editor>, window: &mut Window| {
            window.on_next_frame(move |window, cx| {
                editor
                    .focus_handle(cx)
                    .dispatch_action(action.as_ref(), window, cx);
            });
        };
        match self.mode {
            MarkdownPreviewMode::Default => {
                self.reveal_source_selection(vec![range], window, cx);
                if let Some(source) = self.writing.source.clone() {
                    dispatch(source, window);
                }
            }
            MarkdownPreviewMode::Follow => {
                let source = state.editor.clone();
                let Some(workspace) = self.workspace.upgrade() else {
                    return;
                };
                // Activating the source deactivates this view and needs a fresh entity borrow.
                window.defer(cx, move |window, cx| {
                    if !workspace.update(cx, |workspace, cx| {
                        workspace.activate_item(&source, true, true, window, cx)
                    }) {
                        return;
                    }
                    source.update(cx, |editor, cx| {
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::fit()),
                            window,
                            cx,
                            |selections| selections.select_ranges([range]),
                        )
                    });
                    dispatch(source, window);
                });
            }
        }
    }

    fn render_reader_selection(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.reader_selection.as_ref()?;
        Some(
            h_flex()
                .id("markdown-reader-selection")
                .debug_selector(|| "markdown-reader-selection".into())
                .p_1()
                .gap_1()
                .rounded_md()
                .elevation_2(cx)
                .occlude()
                .children(
                    [
                        (IconName::Copy, ui::t("Copy text")),
                        (IconName::Code, ui::t("Copy as Markdown")),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (icon, label))| {
                        IconButton::new(("copy-reading-selection", index), icon)
                            .aria_label(label)
                            .tooltip(ui::Tooltip::text(label))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if let Some(selected) = view.reader_selection.take() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        if index == 0 {
                                            selected.text
                                        } else {
                                            selected.markdown
                                        },
                                    ));
                                    cx.notify();
                                }
                            }))
                    }),
                )
                .when(self.mode == MarkdownPreviewMode::Default, |bar| {
                    let label = ui::t("Show selection in source");
                    bar.child(ui::Divider::vertical()).child(
                        div()
                            .debug_selector(|| "markdown-selection-source".into())
                            .child(
                                IconButton::new("markdown-selection-source", IconName::FileCode)
                                    .aria_label(label)
                                    .tooltip(ui::Tooltip::text(label))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        if view.matches_source(
                                            &view.markdown.read(cx).parsed_markdown_snapshot(),
                                            cx,
                                        ) {
                                            view.set_document_mode(
                                                MarkdownOpenMode::Source,
                                                window,
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    fn reveal_source_selection(
        &mut self,
        selection: Vec<Range<MultiBufferOffset>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_document_mode(MarkdownOpenMode::Source, window, cx);
        if let Some(source) = &self.writing.source {
            source.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::fit()),
                    window,
                    cx,
                    |s| s.select_ranges(selection),
                );
                window.focus(&editor.focus_handle(cx), cx);
            });
        }
    }

    fn toggle_task(
        &mut self,
        parsed: &markdown::ParsedMarkdown,
        range: Range<usize>,
        checked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.matches_source(parsed, cx) {
            return;
        }
        let Some(editor) = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone())
        else {
            return;
        };
        if editor.read(cx).read_only(cx) {
            return;
        }
        if self.mode == MarkdownPreviewMode::Default {
            self.writing.owns_edits = true;
        } else if !self.workspace.upgrade().is_some_and(|workspace| {
            workspace
                .read(cx)
                .pane_for_item_id(editor.entity_id())
                .is_some()
        }) {
            return;
        }
        Self::apply_checkbox_toggle_to_editor(&editor, range, checked, cx);
        self.update_markdown_from_active_editor(false, false, window, cx);
    }

    fn apply_checkbox_toggle_to_editor(
        editor: &Entity<Editor>,
        source_range: std::ops::Range<usize>,
        new_checked: bool,
        cx: &mut App,
    ) {
        let task_marker = if new_checked { "[x]" } else { "[ ]" };
        let expected_existing_marker = if new_checked { "[ ]" } else { "[x]" };

        editor.update(cx, |editor, cx| {
            if editor.read_only(cx) {
                return;
            }
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let start = MultiBufferOffset(source_range.start);
            let end = MultiBufferOffset(source_range.end);
            if source_range.len() != 3
                || end > snapshot.len()
                || snapshot.clip_offset(start, language::Bias::Left) != start
                || snapshot.clip_offset(end, language::Bias::Right) != end
            {
                return;
            }
            let existing_marker: String = snapshot.text_for_range(start..end).collect();
            if !existing_marker.eq_ignore_ascii_case(expected_existing_marker) {
                return;
            }

            editor.edit(
                [(
                    MultiBufferOffset(source_range.start)..MultiBufferOffset(source_range.end),
                    task_marker,
                )],
                cx,
            );
        });
    }
}

fn handle_url_click(
    url: SharedString,
    view: &WeakEntity<MarkdownPreviewView>,
    base_directory: Option<PathBuf>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let (path_part, fragment) = split_local_url_fragment(url.as_ref());

    if path_part.is_empty() {
        if let Some(fragment) = fragment {
            let view = view.clone();
            let slug = SharedString::from(fragment);
            window.defer(cx, move |window, cx| {
                if let Some(view) = view.upgrade() {
                    let markdown = view.read(cx).markdown.clone();
                    let active_editor = view
                        .read(cx)
                        .active_editor
                        .as_ref()
                        .map(|state| state.editor.clone());

                    let source_index =
                        markdown.update(cx, |markdown, cx| markdown.scroll_to_heading(&slug, cx));

                    if let Some(source_index) = source_index {
                        if let Some(editor) = active_editor {
                            MarkdownPreviewView::change_selection_to_source_index(
                                &editor,
                                source_index,
                                true,
                                window,
                                cx,
                            );
                        }
                    }
                }
            });
        }
    } else {
        open_preview_url(
            SharedString::from(path_part),
            fragment.map(SharedString::from),
            base_directory,
            Some(view.clone()),
            workspace,
            window,
            cx,
        );
    }
}

fn open_preview_url(
    url: SharedString,
    fragment: Option<SharedString>,
    base_directory: Option<PathBuf>,
    source_view: Option<WeakEntity<MarkdownPreviewView>>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let decoded_path = urlencoding::decode(&url).unwrap_or_else(|_| Cow::Borrowed(&url));

    // Only `://` URLs skip local handling (a scheme check would misclassify `main.rs:2`); ambiguous links like `tel:123` are tried as files first, then fall back to the URL handler.
    if !decoded_path.contains("://") {
        let parsed_path = PathWithPosition::parse_str(&decoded_path);
        let fragment_position = fragment
            .as_deref()
            .and_then(|fragment| fragment.strip_prefix('L'))
            .and_then(source_position_from_fragment);

        if workspace
            .read_with(cx, |workspace, cx| {
                MarkdownPreviewView::is_markdown_path(
                    &parsed_path.path,
                    workspace.project().read(cx).languages(),
                )
            })
            .is_ok_and(|is_markdown| is_markdown)
        {
            let link_target = if let Some(row) = parsed_path.row {
                Some(PreviewLinkTarget::Position {
                    row: row.saturating_sub(1),
                    column: parsed_path.column.unwrap_or(1).saturating_sub(1),
                })
            } else if let Some((row, column)) = fragment_position {
                Some(PreviewLinkTarget::Position { row, column })
            } else {
                fragment.map(PreviewLinkTarget::Heading)
            };
            open_markdown_link(
                parsed_path.path.to_string_lossy().into_owned(),
                link_target,
                decoded_path.into_owned(),
                base_directory,
                source_view,
                workspace,
                window,
                cx,
            );
            return;
        }

        let path_with_position = if parsed_path.row.is_some() {
            Some(decoded_path.to_string())
        } else {
            fragment_position.map(|(row, column)| {
                if column == 0 {
                    format!("{decoded_path}:{}", row + 1)
                } else {
                    format!("{decoded_path}:{}:{}", row + 1, column + 1)
                }
            })
        };

        if let Some(path_with_position) = path_with_position {
            open_preview_path_with_position(
                path_with_position,
                decoded_path.into_owned(),
                base_directory,
                workspace,
                window,
                cx,
            );
            return;
        }
    }

    if let Some(workspace) = workspace.upgrade() {
        workspace.update(cx, |workspace, cx| {
            workspace.open_url_or_file(&decoded_path, base_directory.as_deref(), window, cx);
        });
    } else {
        cx.open_url(url.as_ref());
    }
}

fn find_preview_for_buffer(
    workspace: &Workspace,
    buffer: &Entity<Buffer>,
    cx: &App,
) -> Option<Entity<MarkdownPreviewView>> {
    workspace
        .items_of_type::<MarkdownPreviewView>(cx)
        .find(|view| {
            view.read(cx).mode == MarkdownPreviewMode::Default
                && view.read(cx).is_previewing(buffer, cx)
        })
}

fn open_markdown_link(
    path: String,
    link_target: Option<PreviewLinkTarget>,
    fallback_url: String,
    base_directory: Option<PathBuf>,
    source_view: Option<WeakEntity<MarkdownPreviewView>>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let show_source = window.modifiers().alt;
    let open_target = resolve_open_target(
        workspace,
        PathMatching::Exact,
        &path,
        base_directory.as_deref(),
        cx,
    );
    let workspace = workspace.clone();
    let workspace_for_error = workspace.clone();
    let task = window.spawn(cx, async move |cx| {
        let target_path = open_target
            .await
            .filter(|open_target| open_target.is_file())
            .map(|open_target| open_target.path().path.clone());
        let Some(abs_path) = target_path else {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_url_or_file(&fallback_url, base_directory.as_deref(), window, cx);
            })?;
            return anyhow::Ok(());
        };

        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
        let (worktree, relative_path) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(abs_path, false, cx)
            })
            .await
            .context("resolving Markdown preview link worktree")?;
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(
                    ProjectPath {
                        worktree_id,
                        path: relative_path,
                    },
                    cx,
                )
            })
            .await
            .context("opening Markdown preview link buffer")?;

        workspace.update_in(cx, |workspace, window, cx| {
            if show_source {
                let source = workspace.items_of_type::<Editor>(cx).find(|editor| {
                    editor.read(cx).buffer().read(cx).as_singleton().as_ref() == Some(&buffer)
                });
                let editor = if let Some(source) = source {
                    workspace.activate_item(&source, true, true, window, cx);
                    source
                } else if let Some(view) = find_preview_for_buffer(workspace, &buffer, cx)
                    && view.read(cx).writing.owns_edits
                {
                    workspace.activate_item(&view, true, true, window, cx);
                    view.update(cx, |view, cx| {
                        view.set_document_mode(MarkdownOpenMode::Source, window, cx)
                    });
                    let Some(source) = view.read(cx).writing.source.clone() else {
                        return;
                    };
                    source
                } else {
                    let editor = cx.new(|cx| {
                        Editor::for_buffer(
                            buffer.clone(),
                            Some(workspace.project().clone()),
                            window,
                            cx,
                        )
                    });
                    let pane = workspace.active_pane().clone();
                    MarkdownPreviewView::add_source_editor(workspace, &pane, &editor, window, cx);
                    editor
                };
                if let Some(PreviewLinkTarget::Position { row, column }) = link_target {
                    let point = buffer
                        .read(cx)
                        .snapshot()
                        .point_from_external_input(row, column);
                    editor.update(cx, |editor, cx| {
                        editor.go_to_singleton_buffer_point(point, window, cx)
                    });
                }
                return;
            }
            if let Some(source_view) = source_view.as_ref().and_then(|view| view.upgrade())
                && source_view.read(cx).is_previewing(&buffer, cx)
            {
                source_view.update(cx, |view, cx| {
                    view.navigate_to_link_target(link_target, window, cx);
                });
                return;
            }

            if let Some(existing_view) = find_preview_for_buffer(workspace, &buffer, cx) {
                workspace.activate_item(&existing_view, true, true, window, cx);
                existing_view.update(cx, |view, cx| {
                    if view.writing.source.is_some() {
                        view.set_document_mode(MarkdownOpenMode::Preview, window, cx);
                    }
                    view.navigate_to_link_target(link_target, window, cx);
                });
                return;
            }

            let editor = cx.new(|cx| {
                Editor::for_buffer(buffer, Some(workspace.project().clone()), window, cx)
            });
            let preview = MarkdownPreviewView::create_markdown_view(workspace, editor, window, cx);
            let pane = source_view
                .as_ref()
                .and_then(|view| view.upgrade())
                .and_then(|view| workspace.pane_for(&view))
                .unwrap_or_else(|| workspace.active_pane().clone());
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(preview.clone()), true, true, None, window, cx);
            });
            preview.update(cx, |view, cx| {
                view.navigate_to_link_target(link_target, window, cx);
            });
        })?;
        anyhow::Ok(())
    });
    task.detach_and_notify_err(workspace_for_error, window, cx);
}

fn open_preview_path_with_position(
    path_with_position: String,
    fallback_path: String,
    base_directory: Option<PathBuf>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let open_target = resolve_open_target(
        workspace,
        PathMatching::Exact,
        &path_with_position,
        base_directory.as_deref(),
        cx,
    );
    let workspace = workspace.clone();
    let workspace_for_error = workspace.clone();
    let task = window.spawn(cx, async move |cx| {
        let opened = if let Some(open_target) = open_target.await {
            open_resolved_target(&workspace, &open_target, cx)
                .await
                .context("opening Markdown preview link")?
        } else {
            false
        };

        if !opened {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_url_or_file(&fallback_path, base_directory.as_deref(), window, cx);
            })?;
        }

        anyhow::Ok(())
    });
    task.detach_and_notify_err(workspace_for_error, window, cx);
}

fn resolve_preview_image(
    dest_url: &str,
    base_directory: Option<&Path>,
    workspace_directory: Option<&Path>,
    project: Option<&Entity<Project>>,
    source_project_path: Option<&ProjectPath>,
    client_path_style: PathStyle,
    cx: &App,
) -> Option<ImageSource> {
    if dest_url.starts_with("data:") {
        return None;
    }

    if dest_url.starts_with("http://") || dest_url.starts_with("https://") {
        return Some(ImageSource::Resource(Resource::Uri(SharedUri::from(
            dest_url.to_string(),
        ))));
    }

    let decoded = urlencoding::decode(dest_url)
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| dest_url.to_string());
    let workspace_relative_path = ['/', '\\']
        .iter()
        .find_map(|prefix| decoded.strip_prefix(*prefix));

    if let (Some(project), Some(source_project_path)) = (project, source_project_path) {
        let project_path = resolve_project_path_for_preview_image(
            &decoded,
            workspace_relative_path,
            source_project_path,
            project,
            cx,
        );
        if let Some(project_path) = project_path {
            let is_remote = project
                .read(cx)
                .worktree_for_id(project_path.worktree_id, cx)
                .is_some_and(|worktree| !worktree.read(cx).is_local());
            if is_remote {
                return Some(image_store::project_image_source(
                    project.downgrade(),
                    project_path,
                ));
            }

            let path = project.read(cx).absolute_path(&project_path, cx)?;
            return path
                .exists()
                .then(|| ImageSource::Resource(Resource::Path(Arc::from(path.as_path()))));
        } else if project.read(cx).is_remote() {
            return None;
        }
    }

    let path = if let (Some(stripped), Some(root)) = (workspace_relative_path, workspace_directory)
    {
        // A second leading separator leaves a rooted path, which would replace
        // the workspace root when joined.
        if client_path_style.has_root(Path::new(stripped)) {
            return None;
        }
        client_path_style.normalize_lexically(client_path_style.join(root, stripped))
    } else if client_path_style.has_root(Path::new(&decoded)) {
        PathBuf::from(decoded)
    } else {
        client_path_style.normalize_lexically(client_path_style.join(base_directory?, decoded))
    };

    path.exists()
        .then(|| ImageSource::Resource(Resource::Path(Arc::from(path.as_path()))))
}

fn resolve_project_path_for_preview_image(
    decoded_path: &str,
    workspace_relative_path: Option<&str>,
    source_project_path: &ProjectPath,
    project: &Entity<Project>,
    cx: &App,
) -> Option<ProjectPath> {
    let worktree = project
        .read(cx)
        .worktree_for_id(source_project_path.worktree_id, cx)?;
    let path_style = worktree.read(cx).path_style();

    if workspace_relative_path.is_none() && path_style.is_absolute(Path::new(decoded_path)) {
        return project
            .read(cx)
            .project_path_for_absolute_path(Path::new(decoded_path), cx);
    }

    let source_directory = source_project_path.path.parent()?;
    let path = if let Some(workspace_relative_path) = workspace_relative_path {
        RelPath::new(Path::new(workspace_relative_path), path_style)
            .ok()?
            .into_owned()
    } else {
        let joined_path = path_style
            .normalize_lexically(path_style.join(source_directory.as_std_path(), decoded_path));
        RelPath::new(&joined_path, path_style).ok()?.into_owned()
    };

    Some(ProjectPath {
        worktree_id: source_project_path.worktree_id,
        path: path.into(),
    })
}

impl Focusable for MarkdownPreviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<MarkdownPreviewEvent> for MarkdownPreviewView {}
impl EventEmitter<SearchEvent> for MarkdownPreviewView {}

impl Item for MarkdownPreviewView {
    type Event = MarkdownPreviewEvent;

    fn window_transfer(&self, source: WeakEntity<Self>, cx: &App) -> Option<WindowItemTransfer> {
        let Some(state) = self.transfer_state(cx) else {
            return Some(WindowItemTransfer::unavailable());
        };
        let state = Rc::new(state);
        let check = state.clone();
        Some(WindowItemTransfer::new(
            move |workspace, window, cx| {
                let original = source.upgrade().context("Markdown view closed")?;
                state.rebuild(&original, workspace, window, cx)
            },
            move |view, cx| check.matches(view, cx),
        ))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            self.writing
                .source
                .as_ref()
                .or_else(|| self.active_editor.as_ref().map(|state| &state.editor))
                .map(|editor| editor.clone().into())
        } else {
            None
        }
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(match self.writing.mode() {
            MarkdownOpenMode::Source => IconName::Code,
            MarkdownOpenMode::Write => IconName::Pencil,
            MarkdownOpenMode::Preview => IconName::Book,
        }))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let preview = self.self_handle.clone();
        let editor = self
            .active_editor
            .as_ref()
            .map(|editor_state| editor_state.editor.read(cx));
        let max_title_len = params.max_title_len.unwrap_or(MAX_TAB_TITLE_LEN);

        // Like editor tabs, the title is only the file name, since `tab_content_text` can be a
        // full path for files outside the project. The directories needed to tell apart files
        // with the same name are shown in the description.
        let mode = self.writing.mode_name();
        let title = match editor {
            Some(editor) if params.truncate_title_middle => format!("{mode} {}", editor.title(cx)),
            Some(editor) => format!(
                "{mode} {}",
                util::truncate_and_trailoff(&editor.title(cx), max_title_len)
            ),
            None => ui::t("Markdown Preview").to_string(),
        };
        let description = editor
            .zip(params.detail)
            .and_then(|(editor, detail)| editor.tab_description(detail, cx))
            .map(|description| util::truncate_and_trailoff(&description, max_title_len));

        h_flex()
            .gap_1()
            .when(!params.selected, |tab| tab.track_focus(&self.focus_handle))
            .when(params.truncate_title_middle, |this| {
                this.w_full().min_w_0().overflow_hidden()
            })
            .on_action(move |action: &CloseAndReturnToEditor, window, cx| {
                preview
                    .update(cx, |preview, cx| {
                        preview.close_and_return_to_editor(action, window, cx);
                    })
                    .ok();
            })
            .child(
                Label::new(title)
                    .single_line()
                    .color(params.text_color())
                    .when(params.truncate_title_middle, |this| {
                        this.truncate_middle().flex_1()
                    }),
            )
            .when_some(description, |this, description| {
                this.child(
                    Label::new(description)
                        .single_line()
                        .size(LabelSize::XSmall)
                        .when(params.truncate_title_middle, |this| {
                            this.truncate_start().flex_shrink()
                        })
                        .color(Color::Muted),
                )
            })
            .into_any_element()
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        self.active_editor
            .as_ref()
            .map(|editor_state| {
                let title = editor_state.editor.read(cx).tab_content_text(detail, cx);
                let mode = self.writing.mode_name();
                format!("{mode} {title}").into()
            })
            .unwrap_or_else(|| SharedString::from(ui::t("Markdown Preview")))
    }

    // Save As writes the source file, so suggest its name rather than the tab text, which can be a
    // full path for files outside the project.
    fn suggested_filename(&self, cx: &App) -> SharedString {
        self.active_editor
            .as_ref()
            .map(|editor_state| editor_state.editor.read(cx).suggested_filename(cx))
            .unwrap_or_else(|| SharedString::from(ui::t("Markdown Preview")))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        self.active_editor
            .as_ref()?
            .editor
            .read(cx)
            .tab_tooltip_text(cx)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Markdown Preview Opened")
    }

    fn tab_extra_context_menu_actions(
        &self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn Action>)> {
        vec![(
            ui::t("Show Source").into(),
            Box::new(CloseAndReturnToEditor),
        )]
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != MarkdownPreviewMode::Default {
            return;
        }
        if let Some(editor) = self.find_canonical_editor(workspace, cx)
            && self
                .active_editor
                .as_ref()
                .is_none_or(|s| s.editor != editor)
        {
            self.set_editor(editor, window, cx);
        }
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.active_editor
            .as_ref()?
            .editor
            .read(cx)
            .active_project_path(cx)
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        visit: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        if self.writing.owns_edits
            && let Some(state) = &self.active_editor
        {
            state.editor.read(cx).for_each_project_item(cx, visit);
        }
    }

    fn capability(&self, cx: &App) -> language::Capability {
        self.active_editor
            .as_ref()
            .map_or(language::Capability::ReadOnly, |state| {
                state.editor.read(cx).capability(cx)
            })
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.active_editor
            .as_ref()
            .is_some_and(|state| state.editor.read(cx).has_deleted_file(cx))
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.writing.owns_edits
            && self
                .active_editor
                .as_ref()
                .is_some_and(|state| state.editor.read(cx).is_dirty(cx))
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.writing.owns_edits
            && self
                .active_editor
                .as_ref()
                .is_some_and(|state| state.editor.read(cx).has_conflict(cx))
    }

    fn can_save(&self, cx: &App) -> bool {
        self.active_editor
            .as_ref()
            .is_some_and(|editor_state| editor_state.editor.read(cx).can_save(cx))
    }

    fn can_save_as(&self, cx: &App) -> bool {
        self.active_editor
            .as_ref()
            .is_some_and(|editor_state| editor_state.editor.read(cx).can_save_as(cx))
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.flush_language_picker(window, cx);
        self.active_editor
            .as_ref()
            .map(|editor_state| {
                editor_state
                    .editor
                    .update(cx, |editor, cx| editor.save(options, project, window, cx))
            })
            .unwrap_or_else(|| Task::ready(Ok(())))
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: project::ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.flush_language_picker(window, cx);
        self.active_editor
            .as_ref()
            .map(|editor_state| {
                editor_state
                    .editor
                    .update(cx, |editor, cx| editor.save_as(project, path, window, cx))
            })
            .unwrap_or_else(|| Task::ready(Ok(())))
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(state) = self
            .active_editor
            .as_ref()
            .filter(|_| self.writing.owns_edits)
        else {
            return Task::ready(Ok(()));
        };
        let workspace = self.workspace.clone();
        let editor = state.editor.clone();
        let id = cx.entity_id();
        // Pane::save_item calls reload while holding the pane. Inspect sibling
        // tabs on the next turn, before discarding a potentially shared buffer.
        window.spawn(cx, async move |cx| {
            let shared = workspace.read_with(cx, |workspace, cx| {
                let buffer = editor.read(cx).buffer().read(cx).as_singleton();
                workspace.items(cx).any(|item| {
                    item.item_id() != id
                        && item.buffer_kind(cx) == ItemBufferKind::Singleton
                        && buffer.as_ref().is_some_and(|buffer| {
                            item.project_item_model_ids(cx)
                                .contains(&buffer.entity_id())
                        })
                })
            })?;
            if shared {
                return Ok(());
            }
            editor
                .update_in(cx, |editor, window, cx| editor.reload(project, window, cx))?
                .await
        })
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        match event {
            MarkdownPreviewEvent::SourceEdited => f(workspace::item::ItemEvent::Edit),
            MarkdownPreviewEvent::SourceDirtyChanged
            | MarkdownPreviewEvent::DocumentModeChanged => f(workspace::item::ItemEvent::UpdateTab),
            MarkdownPreviewEvent::SourceEditorChanged
            | MarkdownPreviewEvent::SourceFileHandleChanged => {
                f(workspace::item::ItemEvent::UpdateTab);
                f(workspace::item::ItemEvent::UpdateBreadcrumbs);
            }
        }
    }

    fn buffer_kind(&self, _cx: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        if let Some(source) = &self.writing.source {
            return Some(Box::new(source.clone()));
        }
        Some(Box::new(handle.clone()))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let Some(active_editor) = self.active_editor.as_ref() else {
            return Task::ready(None);
        };

        let Some(project) = active_editor.editor.read(cx).project() else {
            return Task::ready(None);
        };

        let language_registry = project.read(cx).languages().clone();

        let clone = MarkdownPreviewView::new(
            MarkdownPreviewMode::Default,
            active_editor.editor.clone(),
            self.workspace.clone(),
            language_registry,
            window,
            cx,
        );
        clone.update(cx, |view, cx| {
            view.apply_document_mode(self.writing.mode(), window, cx)
        });
        Task::ready(Some(clone))
    }

    fn set_nav_history(
        &mut self,
        history: ItemNavHistory,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(nav_history) = self.nav_history.as_mut() {
            nav_history.push::<()>(None, None, cx);
        }
    }
}

fn back_to_top_button(
    cx: &App,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id("markdown-back-to-top-surface")
        .absolute()
        .bottom_3()
        .right_4()
        .rounded_full()
        .size(px(30.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(cx.theme().colors().element_hover))
        .active(|style| style.bg(cx.theme().colors().element_active))
        .bg(cx.theme().colors().elevated_surface_background)
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .shadow_sm()
        .occlude()
        .debug_selector(|| "markdown-back-to-top".into())
        .role(gpui::Role::Button)
        .aria_label(ui::t("Back to top"))
        .tooltip(ui::Tooltip::text(ui::t("Back to top")))
        .on_click(on_click)
        .child(Icon::new(IconName::ArrowUp).size(IconSize::Small))
}

impl Render for MarkdownPreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.enforce_read_only(window, cx);
        if self.writing.needs_initial_block && self.focus_handle.contains_focused(window, cx) {
            self.open_initial_block(window, cx);
        }
        if self.focus_handle.is_focused(window)
            && let Some(editor) = self
                .writing
                .source
                .as_ref()
                .or_else(|| self.writing.active_editor())
        {
            window.focus(&editor.focus_handle(cx), cx);
        }
        let theme = self.resolve_preview_theme(cx);
        let bg_color = theme.colors().editor_background;
        let preview_font_size = ThemeSettings::get_global(cx).markdown_preview_font_size(cx);
        let hovered_url = self.hovered_url.clone();
        div()
            .image_cache(self.image_cache.clone())
            .id("MarkdownPreview")
            .debug_selector(|| "document-pane".into())
            .key_context("MarkdownPreview")
            .track_focus(&self.focus_handle(cx))
            .on_hover(cx.listener(|view, hovered, _window, cx| {
                if !hovered && view.hovered_url.take().is_some() {
                    cx.notify();
                }
            }))
            .on_action(
                cx.listener(|this, _: &crate::ShowTableOfContents, window, cx| {
                    if let Some(source) = &this.writing.source {
                        outline::open_source_outline(source, window, cx);
                    } else {
                        this.open_outline(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|view, _: &writing::ToggleWritingMode, window, cx| {
                    view.toggle_writing_mode(window, cx)
                }),
            )
            .on_action(cx.listener(MarkdownPreviewView::scroll_page_up))
            .on_action(cx.listener(MarkdownPreviewView::scroll_page_down))
            .on_action(cx.listener(MarkdownPreviewView::scroll_up))
            .on_action(cx.listener(MarkdownPreviewView::scroll_down))
            .on_action(cx.listener(MarkdownPreviewView::scroll_up_by_item))
            .on_action(cx.listener(MarkdownPreviewView::scroll_down_by_item))
            .on_action(cx.listener(MarkdownPreviewView::scroll_to_top))
            .on_action(cx.listener(MarkdownPreviewView::scroll_to_bottom))
            .on_action(cx.listener(MarkdownPreviewView::close_and_return_to_editor))
            .on_action(cx.listener(MarkdownPreviewView::increase_font_size))
            .on_action(cx.listener(MarkdownPreviewView::decrease_font_size))
            .on_action(cx.listener(MarkdownPreviewView::reset_font_size))
            .w_full()
            .flex_1()
            .min_h_0()
            .relative()
            .bg(bg_color)
            .flex()
            .flex_col()
            .children(self.document_toolbar(cx))
            .child(if let Some(source) = self.writing.source.as_ref() {
                div()
                    .size_full()
                    .flex_1()
                    .min_h_0()
                    .child(source.clone())
                    .into_any_element()
            } else {
                div()
                    .relative()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        WithRemSize::new(preview_font_size).size_full().child(
                            div()
                                .id("markdown-preview-scroll-container")
                                .size_full()
                                .overflow_y_scroll()
                                .track_scroll(&self.scroll_handle)
                                .restrict_scroll_to_axis()
                                .pt_4()
                                .px(px(24.))
                                .pb(px(56.))
                                .when(
                                    !self
                                        .markdown
                                        .read(cx)
                                        .parsed_markdown_snapshot()
                                        .headings
                                        .is_empty(),
                                    |element| element.pr(px(40.)),
                                )
                                .child({
                                    let markdown_element =
                                        self.render_markdown_element(&theme, window, cx);
                                    let max_width =
                                        MarkdownPreviewSettings::get_global(cx).max_width;
                                    let view = cx.weak_entity();
                                    let content = right_click_menu("markdown-preview-context-menu")
                                        .trigger(move |_, _, _| markdown_element)
                                        .maybe_menu(move |window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.document_context_menu(window, cx)
                                            })
                                            .log_err()
                                            .flatten()
                                        });
                                    div()
                                        .debug_selector(|| "markdown-document-content".into())
                                        .w_full()
                                        .when_some(max_width, |this, max_width| {
                                            this.max_w(max_width).mx_auto()
                                        })
                                        .child(content)
                                }),
                        ),
                    )
                    .custom_scrollbars(
                        Scrollbars::for_settings::<EditorSettingsScrollbarProxy>()
                            .show_along(ScrollAxes::Vertical)
                            .tracked_scroll_handle(&self.scroll_handle),
                        window,
                        cx,
                    )
                    .into_any_element()
            })
            .when(
                self.writing.source.is_none() && self.show_back_to_top,
                |view| {
                    view.child(back_to_top_button(
                        cx,
                        cx.listener(|view, _, window, cx| {
                            view.scroll_to_top(&ScrollToTop, window, cx);
                        }),
                    ))
                },
            )
            .when(self.writing.source.is_none(), |this| {
                this.children(self.render_outline(window, cx))
            })
            .when_some(hovered_url, |this, hovered_url| {
                this.child(
                    div()
                        .absolute()
                        .bottom_2()
                        .left_0()
                        .max_w_full()
                        .overflow_hidden()
                        .child(LinkPreview::new(hovered_url.as_ref(), cx)),
                )
            })
    }
}

impl SearchableItem for MarkdownPreviewView {
    type Match = Range<usize>;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn get_matches(&self, _window: &mut Window, cx: &mut App) -> (Vec<Self::Match>, SearchToken) {
        (
            self.markdown.read(cx).search_highlights().to_vec(),
            SearchToken::default(),
        )
    }

    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let had_highlights = !self.markdown.read(cx).search_highlights().is_empty();
        self.markdown.update(cx, |markdown, cx| {
            markdown.clear_search_highlights(cx);
        });
        if had_highlights {
            cx.emit(SearchEvent::MatchesInvalidated);
        }
    }

    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        active_match_index: Option<usize>,
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        debug_assert!(
            matches
                .windows(2)
                .all(|ranges| (ranges[0].start, ranges[0].end) <= (ranges[1].start, ranges[1].end))
        );
        let old_highlights = self.markdown.read(cx).search_highlights();
        let changed = old_highlights != matches;
        self.markdown.update(cx, |markdown, cx| {
            markdown.set_search_highlights(matches.to_vec(), active_match_index, cx);
        });
        if changed {
            cx.emit(SearchEvent::MatchesInvalidated);
        }
    }

    fn query_suggestion(
        &mut self,
        _seed_query_override: Option<SeedQuerySetting>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.markdown
            .read(cx)
            .selected_source()
            .unwrap_or_default()
            .to_string()
    }

    fn activate_match(
        &mut self,
        index: usize,
        matches: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(match_range) = matches.get(index) {
            let start = match_range.start;
            self.markdown.update(cx, |markdown, cx| {
                markdown.set_active_search_highlight(Some(index), cx);
                markdown.request_autoscroll_to_source_index(start, cx);
            });
        }
    }

    fn select_matches(
        &mut self,
        _matches: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        let markdown = self.markdown.read(cx);
        let source = markdown.source().to_string();
        let non_rendered_ranges = markdown.non_rendered_source_ranges();
        cx.background_spawn(async move {
            filter_non_rendered_matches(query.search_str(&source), &non_rendered_ranges)
        })
    }

    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if matches.is_empty() {
            return None;
        }

        let markdown = self.markdown.read(cx);
        let current_source_index = markdown
            .active_search_highlight()
            .and_then(|i| markdown.search_highlights().get(i))
            .map(|m| m.start)
            .or(self.active_source_index)
            .unwrap_or(0);

        match direction {
            Direction::Next => matches
                .iter()
                .position(|m| m.start >= current_source_index)
                .or(Some(0)),
            Direction::Prev => matches
                .iter()
                .rposition(|m| m.start <= current_source_index)
                .or(Some(matches.len().saturating_sub(1))),
        }
    }
}

impl SerializableItem for MarkdownPreviewView {
    fn serialized_item_kind() -> &'static str {
        "MarkdownPreviewView"
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = persistence::MarkdownPreviewDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (abs_path, mode_value) = db
                .get_preview(item_id, workspace_id)?
                .context("No markdown preview entry found")?;
            let (mode, document_mode) = MarkdownPreviewMode::from_db(mode_value);

            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(abs_path.clone(), false, cx)
                })
                .await
                .context("Path not found")?;
            let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

            let project_path = ProjectPath {
                worktree_id,
                path: relative_path,
            };

            let buffer = project
                .update(cx, |project, cx| project.open_buffer(project_path, cx))
                .await?;

            cx.update(|window, cx| {
                let language_registry = project.read(cx).languages().clone();
                let editor =
                    cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
                let view = MarkdownPreviewView::new(
                    mode,
                    editor,
                    workspace,
                    language_registry,
                    window,
                    cx,
                );
                view.update(cx, |view, cx| {
                    view.apply_document_mode(document_mode, window, cx)
                });
                view
            })
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = persistence::MarkdownPreviewDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "markdown_previews", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // This record contains no text. A successful closing task tells the
        // workspace it may skip the save prompt and restore all edits from disk.
        if closing && self.is_dirty(cx) {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let editor = self.active_editor.as_ref()?.editor.clone();
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        let file = buffer.read(cx).file()?;
        let worktree_id = file.worktree_id(cx);
        let abs_path = workspace
            .project()
            .read(cx)
            .worktree_for_id(worktree_id, cx)?
            .read(cx)
            .absolutize(file.path());
        let mode = self.mode.to_db(self.writing.mode());
        let db = persistence::MarkdownPreviewDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_preview(item_id, workspace_id, abs_path, mode).await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        matches!(
            event,
            MarkdownPreviewEvent::SourceEditorChanged
                | MarkdownPreviewEvent::SourceFileHandleChanged
                | MarkdownPreviewEvent::DocumentModeChanged
        )
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct MarkdownPreviewDb(ThreadSafeConnection);

    impl Domain for MarkdownPreviewDb {
        const NAME: &str = stringify!(MarkdownPreviewDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE markdown_previews (
                workspace_id INTEGER,
                item_id INTEGER,
                abs_path BLOB,
                mode INTEGER NOT NULL DEFAULT 0,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(MarkdownPreviewDb, [WorkspaceDb]);

    impl MarkdownPreviewDb {
        query! {
            pub async fn save_preview(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                abs_path: PathBuf,
                mode: i64
            ) -> Result<()> {
                INSERT OR REPLACE INTO markdown_previews(item_id, workspace_id, abs_path, mode)
                VALUES (?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_preview(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<(PathBuf, i64)>> {
                SELECT abs_path, mode
                FROM markdown_previews
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod document_modes;
    mod task_items;
    use crate::CloseAndReturnToEditor;
    use crate::markdown_preview_view::ImageSource;
    use crate::markdown_preview_view::Resource;
    use crate::markdown_preview_view::resolve_preview_image;
    use crate::markdown_preview_view::resolve_project_path_for_preview_image;
    use buffer_diff::BufferDiff;
    use editor::Editor;
    use editor::items::open_resolved_target;
    use fs::FakeFs;
    use gpui::UpdateGlobal as _;
    use gpui::{
        App, AppContext as _, Entity, Focusable as _, Modifiers, MouseButton, MouseDownEvent,
        MouseUpEvent, TestAppContext, VisualTestContext, WindowHandle, px,
    };
    use language::{Buffer, DiskState, Point};
    use project::{Project, ProjectPath};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use util::path;
    use util::paths::{PathStyle, PathWithPosition};
    use util::rel_path::{RelPath, rel_path};
    use util::test::TempTree;
    use workspace::SplitDirection;
    use workspace::item::{Item, ItemHandle, SerializableItem};
    use workspace::path_link::{OpenTarget, OpenTargetFoundBy};
    use workspace::{
        AppState, ItemId, MultiWorkspace, OpenOptions, OpenVisible, Pane, SaveIntent, Workspace,
        WorkspaceId, open_paths,
    };

    use super::{
        MarkdownOpenMode, MarkdownPreviewView, open_preview_url, reset_persisted_font_size,
    };

    fn window_for_transfer(
        origin: &Entity<Workspace>,
        cx: &mut TestAppContext,
    ) -> WindowHandle<MultiWorkspace> {
        cx.add_window(|window, cx| {
            let state = origin.read(cx).app_state().clone();
            let project = origin.read(cx).project().clone();
            let workspace = cx.new(|cx| Workspace::new(None, project, state, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        })
    }

    async fn transfer_document(
        text: &str,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        WindowHandle<MultiWorkspace>,
        Entity<MarkdownPreviewView>,
    ) {
        let (project, origin, window) =
            markdown_workspace(cx, json!({"note.md": text}), false).await;
        open_project_file(cx, &project, &window, "note.md", None, true).await;
        let source = origin.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<MarkdownPreviewView>(cx)
                .expect("document")
        });
        (origin, window, source)
    }

    fn move_document(
        origin: &Entity<Workspace>,
        source: &Entity<MarkdownPreviewView>,
        cx: &mut TestAppContext,
    ) -> Entity<MarkdownPreviewView> {
        let transfer = cx.update(|cx| source.window_transfer(cx).expect("document transfer"));
        let other = window_for_transfer(origin, cx);
        let replacement = other
            .update(cx, |destination, window, cx| {
                let workspace = destination.workspace();
                let item = transfer
                    .rebuild(workspace, window, cx)
                    .expect("same project");
                assert!(transfer.matches(source, cx));
                assert!(transfer.matches(item.as_ref(), cx));
                let replacement = item.downcast::<MarkdownPreviewView>().expect("document");
                workspace.update(cx, |workspace, cx| {
                    workspace.add_item_to_active_pane(item, None, false, window, cx);
                });
                replacement.window_binding_changed(None, cx);
                window.focus(&replacement.focus_handle(cx), cx);
                replacement
            })
            .expect("destination");
        cx.run_until_parked();
        replacement
    }

    #[gpui::test]
    async fn window_transfer_rebinds_preview_to_its_destination_editor(cx: &mut TestAppContext) {
        let (project, origin, window) =
            markdown_workspace(cx, json!({"note.md": "# title"}), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let editor = open_project_file(cx, &project, &window, "note.md", None, true)
            .await
            .downcast::<Editor>()
            .expect("editor");
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        let other = window_for_transfer(&origin, cx);
        let (moved, owner, transfer) = other
            .update(cx, |destination, window, cx| {
                let workspace = destination.workspace();
                let transfer = preview.window_transfer(cx).expect("preview transfer");
                let document = transfer
                    .rebuild(workspace, window, cx)
                    .expect("same project");
                let moved = document.downcast::<MarkdownPreviewView>().expect("preview");
                let source = editor
                    .window_transfer(cx)
                    .expect("editor transfer")
                    .rebuild(workspace, window, cx)
                    .expect("source editor");
                let owner = source.downcast::<Editor>().expect("new editor");
                workspace.update(cx, |workspace, cx| {
                    workspace.set_restoring_workspace(true);
                    workspace.add_item_to_active_pane(document, None, false, window, cx);
                    workspace.add_item_to_active_pane(source, None, false, window, cx);
                });
                (moved, owner, transfer)
            })
            .expect("destination");
        cx.run_until_parked();
        cx.update(|cx| {
            let view = moved.read(cx);
            assert!(transfer.matches(&moved, cx));
            assert_eq!(view.active_editor.as_ref().expect("owner").editor, owner);
            assert_ne!(owner, editor);
            assert!(!view.writing.owns_edits);
        });
    }

    #[gpui::test]
    async fn window_transfer_preserves_finished_reader_selection(cx: &mut TestAppContext) {
        let (origin, window, source) =
            transfer_document(&"示例文本 Markdown text ".repeat(20), cx).await;
        let selected = {
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            let page = visual
                .debug_bounds("markdown-document-content")
                .expect("page");
            let left = page.origin + gpui::point(px(40.), px(9.));
            let right = left + gpui::point(px(144.), px(0.));
            visual.simulate_mouse_down(right, MouseButton::Left, Modifiers::default());
            visual.simulate_mouse_move(left, Some(MouseButton::Left), Modifiers::default());
            visual.run_until_parked();
            visual.update(|_, cx| {
                let blocked = source.window_transfer(cx).expect("drag veto");
                assert!(!blocked.matches(&source, cx));
            });
            visual.simulate_mouse_up(left, MouseButton::Left, Modifiers::default());
            visual.run_until_parked();
            visual.update(|_, cx| {
                let view = source.read(cx);
                let selected = view
                    .markdown
                    .read(cx)
                    .selected_source()
                    .expect("range")
                    .to_owned();
                assert!(view.reader_selection.as_ref().expect("selection").reversed);
                selected
            })
        };
        let replacement = move_document(&origin, &source, cx);
        replacement.read_with(cx, |view, cx| {
            assert_eq!(
                view.markdown.read(cx).selected_source(),
                Some(selected.as_str())
            );
            assert!(view.reader_selection.as_ref().expect("selection").reversed);
        });
    }

    #[gpui::test]
    async fn window_transfer_keeps_unsaved_markdown_source_and_selection(cx: &mut TestAppContext) {
        let (origin, window, source) = transfer_document("# Title\n\nBody", cx).await;
        let fs = origin.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).fs().as_fake()
        });
        let writes = fs.write_count_for_path(path!("/project/note.md"));
        let editor = window
            .update(cx, |_, window, cx| {
                source.update(cx, |view, cx| {
                    view.set_document_mode(MarkdownOpenMode::Source, window, cx);
                    let editor = view.writing.source.clone().expect("source editor");
                    editor.update(cx, |editor, cx| {
                        editor.insert("未存\n", window, cx);
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_ranges([
                                editor::MultiBufferOffset(0)..editor::MultiBufferOffset(6)
                            ]);
                        });
                    });
                    editor
                })
            })
            .expect("source window");
        cx.run_until_parked();
        let transfer = cx.update(|cx| source.window_transfer(cx).expect("document transfer"));
        let other = window_for_transfer(&origin, cx);
        let replacement = other
            .update(cx, |destination, window, cx| {
                let workspace = destination.workspace();
                assert!(transfer.rebuild(&origin, window, cx).is_err());
                let item = transfer
                    .rebuild(workspace, window, cx)
                    .expect("same project");
                assert!(transfer.matches(&source, cx));
                assert!(transfer.matches(item.as_ref(), cx));
                let replacement = item.downcast::<MarkdownPreviewView>().expect("document");
                let view = replacement.read(cx);
                assert_eq!(view.workspace, workspace.downgrade());
                assert_eq!(view.writing.mode(), MarkdownOpenMode::Source);
                assert!(view.is_dirty(cx));
                assert!(view.markdown.read(cx).options().defer_parsing);
                let new_editor = view.writing.source.as_ref().expect("new source editor");
                assert_ne!(new_editor, &editor);
                assert_ne!(new_editor.focus_handle(cx), editor.focus_handle(cx));
                assert_eq!(new_editor.read(cx).buffer(), editor.read(cx).buffer());
                assert_eq!(new_editor.read(cx).text(cx), "未存\n# Title\n\nBody");
                assert_eq!(
                    new_editor.read(cx).selections.disjoint_anchors(),
                    editor.read(cx).selections.disjoint_anchors()
                );
                replacement
            })
            .expect("destination");
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("新", window, cx));
                assert!(!transfer.matches(&source, cx));
                assert!(!transfer.matches(&replacement, cx));
                assert_eq!(source.read(cx).workspace, origin.downgrade());
                assert_eq!(editor.read(cx).text(cx), "新\n# Title\n\nBody");
            })
            .expect("source window");
        cx.run_until_parked();
        assert_eq!(fs.write_count_for_path(path!("/project/note.md")), writes);
    }

    #[gpui::test]
    async fn window_transfer_preserves_a_selected_formula(cx: &mut TestAppContext) {
        let formula = "$$x^2$$";
        let (origin, window, source) = transfer_document(formula, cx).await;
        window
            .update(cx, |_, window, cx| {
                source.update(cx, |view, cx| {
                    view.set_document_mode(MarkdownOpenMode::Write, window, cx);
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.edit_formula(0..formula.len(), true, &parsed, window, cx);
                    let writer = view.writing.active_editor().expect("formula editor");
                    writer.update(cx, |editor, cx| {
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_ranges([
                                editor::MultiBufferOffset(3)..editor::MultiBufferOffset(1)
                            ]);
                        });
                    });
                });
            })
            .expect("source window");
        let replacement = move_document(&origin, &source, cx);
        let writer = replacement.read_with(cx, |view, _| {
            view.writing
                .active_editor()
                .expect("restored formula editor")
                .clone()
        });
        writer.update(cx, |editor, cx| {
            assert_eq!(editor.text(cx), "x^2");
            let display = editor.display_snapshot(cx);
            let selection = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&display);
            assert_eq!(selection.tail(), editor::MultiBufferOffset(3));
            assert_eq!(selection.head(), editor::MultiBufferOffset(1));
        });
    }

    #[gpui::test]
    async fn window_transfer_preserves_the_active_markdown_writing_block(cx: &mut TestAppContext) {
        let (origin, window, source) = transfer_document("# Heading\n\nBody", cx).await;
        window
            .update(cx, |_, window, cx| {
                source.update(cx, |view, cx| {
                    view.set_document_mode(MarkdownOpenMode::Write, window, cx);
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.edit_block(12, &parsed, window, cx);
                    let writer = view.writing.active_editor().expect("writing block");
                    writer.update(cx, |editor, cx| editor.insert("文", window, cx));
                });
            })
            .expect("source window");
        let replacement = move_document(&origin, &source, cx);
        let writer = replacement.read_with(cx, |view, _| {
            assert_eq!(view.writing.mode(), MarkdownOpenMode::Write);
            view.writing
                .active_editor()
                .expect("restored writing block")
                .clone()
        });
        writer.update(cx, |editor, cx| {
            assert_eq!(editor.text(cx), "B文ody");
            let snapshot = editor.display_snapshot(cx);
            let caret = editor
                .selections
                .newest::<editor::MultiBufferOffset>(&snapshot)
                .head();
            assert_eq!(caret, editor::MultiBufferOffset(4));
        });
    }

    #[gpui::test]
    async fn document_width_in_preview_and_writing(cx: &mut TestAppContext) {
        let (window, _) = open_markdown_file(cx, "width.md", "# Heading\n\nParagraph").await;
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        for writing in [false, true] {
            if writing {
                preview.update_in(visual, |view, window, cx| {
                    view.toggle_writing_mode(window, cx)
                });
            }
            for (width, limit) in [
                (1500., Some(800.)),
                (1500., Some(1120.)),
                (1500., None),
                (480., None),
                (480., Some(1120.)),
            ] {
                visual.simulate_resize(gpui::size(px(width), px(620.)));
                visual.update(|_, cx| {
                    settings::SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |settings| {
                            let preview = settings.markdown_preview.get_or_insert_default();
                            preview.limit_content_width = Some(limit.is_some());
                            preview.max_width = limit.map(Into::into);
                        });
                    });
                });
                visual.run_until_parked();
                let pane = visual.debug_bounds("document-pane").expect("pane");
                let content = visual
                    .debug_bounds("markdown-document-content")
                    .expect("content");
                assert!(
                    content.left() - pane.left() >= px(24.),
                    "{content:?} in {pane:?}"
                );
                assert!(pane.right() - content.right() >= px(40.));
                let available = pane.size.width - px(64.);
                let expected = limit.map_or(available, |limit| available.min(px(limit)));
                assert!(
                    (content.size.width - expected).abs() <= px(1.),
                    "{content:?} in {pane:?}, limit {limit:?}, writing {writing}"
                );
            }
        }
    }

    #[gpui::test]
    async fn document_tables_fill_the_page_and_standalone_images_are_centered(
        cx: &mut TestAppContext,
    ) {
        let contents = "![Diagram](data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxMjAiIGhlaWdodD0iNjQiPjxyZWN0IHdpZHRoPSIxMjAiIGhlaWdodD0iNjQiIGZpbGw9ImJsdWUiLz48L3N2Zz4=)\n\n| Key | Description |\n| --- | --- |\n| ID | 这是一段很长的中文文本，长列应该得到更多可用空间。 |";
        let (window, _) = open_markdown_file(cx, "layout.md", contents).await;
        let _preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let content = visual
            .debug_bounds("markdown-document-content")
            .expect("content");
        let grid = visual.debug_bounds("markdown_table").expect("table");
        let key = visual
            .debug_bounds("markdown_table_header_cell_0")
            .expect("key");
        let description = visual
            .debug_bounds("markdown_table_header_cell_1")
            .expect("description");
        assert!(
            (content.size.width - grid.size.width).abs() < px(32.),
            "grid {grid:?}, content {content:?}"
        );
        assert!(
            description.size.width > key.size.width * 1.5,
            "columns {key:?}, {description:?}"
        );
        let image = visual.debug_bounds("markdown_image_0").expect("image");
        assert!(
            (image.center().x - grid.center().x).abs() < px(6.),
            "image {image:?}, table {grid:?}"
        );
    }

    #[gpui::test]
    async fn formula_edits_in_place_with_preview_and_shared_undo(cx: &mut TestAppContext) {
        for original in ["$$x^2$$\n", "$$\nx^2\n$$\n", "```math\nx^2\n```\n"] {
            let mut context = cx.new_app();
            let cx = &mut context;
            let (window, source) = open_markdown_file(cx, "formula.md", original).await;
            let preview = open_preview_for_active_editor(cx, &window);
            cx.run_until_parked();
            window
                .update(cx, |_, window, cx| {
                    preview.update(cx, |view, cx| view.toggle_writing_mode(window, cx))
                })
                .unwrap();
            let visual = &mut VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            let formula = visual
                .debug_bounds("markdown-equation")
                .expect("rendered equation");
            visual.simulate_click(formula.center(), Modifiers::default());
            visual.run_until_parked();
            let editor = preview.read_with(visual, |view, _| {
                view.writing.editor.clone().expect("embedded editor")
            });
            assert_eq!(
                editor.read_with(visual, |editor, cx| editor.text(cx)),
                "x^2"
            );
            assert!(visual.debug_bounds("markdown-formula-result").is_some());
            visual.simulate_keystrokes("a");
            visual.executor().advance_clock(super::REPARSE_DEBOUNCE);
            visual.run_until_parked();
            preview.read_with(visual, |view,cx| {
                let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                assert!(parsed.events.iter().any(|(_,event)| matches!(event, markdown::parser::MarkdownEvent::Math { tex,display:true } if tex.trim()=="ax^2")));
            });
            assert_eq!(
                source.read_with(visual, |source, cx| source.text(cx)),
                original.replace("x^2", "ax^2")
            );
            visual.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.undo(&Default::default(), window, cx)
                })
            });
            visual.run_until_parked();
            assert_eq!(
                source.read_with(visual, |source, cx| source.text(cx)),
                original
            );
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
            assert!(visual.debug_bounds("markdown-equation").is_some());
            assert!(visual.debug_bounds("markdown-formula-result").is_none());
        }
    }

    #[gpui::test]
    async fn markdown_image_expands_and_escape_returns_to_document(cx: &mut TestAppContext) {
        let contents = "![Diagram](data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxMjAiIGhlaWdodD0iNjQiPjxyZWN0IHdpZHRoPSIxMjAiIGhlaWdodD0iNjQiIGZpbGw9ImJsdWUiLz48L3N2Zz4=)";
        let (window, _) = open_markdown_file(cx, "diagram.md", contents).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let bounds = visual
            .debug_bounds("markdown_image_0")
            .expect("rendered image");
        visual.simulate_mouse_move(bounds.center(), None, Modifiers::default());
        visual.run_until_parked();
        let expand = visual
            .debug_bounds("expand-document-image")
            .expect("enlarge control");
        assert!(expand.top() - bounds.top() >= px(8.));
        assert!(bounds.right() - expand.right() >= px(8.));
        visual.simulate_click(expand.center(), Modifiers::default());
        visual.run_until_parked();
        let modal = window
            .read_with(visual, |multi, cx| {
                multi.active_modal::<workspace::ImageInspector>(cx)
            })
            .unwrap();
        let inspector = modal.expect("image inspector");
        visual.simulate_keystrokes("=");
        visual.run_until_parked();
        let offset = inspector.read_with(visual, |viewer, _| {
            assert_eq!(viewer.zoom(), 1.5);
            viewer.scroll_offset()
        });
        let center = visual
            .debug_bounds("inspector-viewport")
            .expect("viewport")
            .center();
        let end = center - gpui::point(px(24.), px(18.));
        visual.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        visual.run_until_parked();
        inspector.read_with(visual, |viewer, _| {
            assert_ne!(viewer.scroll_offset(), offset)
        });
        visual.simulate_keystrokes("0");
        visual.run_until_parked();
        inspector.read_with(visual, |viewer, _| {
            assert_eq!(viewer.zoom(), 1.);
            assert_eq!(viewer.scroll_offset(), gpui::point(px(0.), px(0.)));
        });
        visual.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new("escape", menu::Cancel, None)]));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(
            window
                .read_with(visual, |multi, cx| multi
                    .active_modal::<workspace::ImageInspector>(cx))
                .unwrap()
                .is_none()
        );
        visual.update(|window, cx| assert!(preview.focus_handle(cx).contains_focused(window, cx)));
        assert!(preview.read_with(visual, |view, cx| {
            view.active_editor
                .as_ref()
                .is_some_and(|state| !state.editor.read(cx).is_dirty(cx))
        }));
    }

    #[gpui::test]
    async fn table_selection_reveals_native_source_and_copies_column(cx: &mut TestAppContext) {
        let text = "| First | Second |\n| --- | --- |\n| apple | pear |";
        let (window, _) = open_markdown_file(cx, "grid.md", text).await;
        let preview = open_preview_for_active_editor(cx, &window);
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let ranges = ["Second", "pear"].map(|word| {
            let from = text.find(word).expect("column cell");
            editor::MultiBufferOffset(from)..editor::MultiBufferOffset(from + word.len())
        });
        preview.update_in(cx, |preview, window, cx| {
            preview.reveal_source_selection(ranges.to_vec(), window, cx);
            let visible = preview.writing.source.as_ref().expect("source visible");
            assert_eq!(visible.read(cx).selections.count(), 2);
            assert!(visible.focus_handle(cx).is_focused(window));
        });
        cx.dispatch_action(editor::actions::Copy);
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("Second\npear")
        );
    }

    #[gpui::test]
    async fn reader_selection_centers_on_text_in_either_direction(cx: &mut TestAppContext) {
        let source = "示例文本 Markdown text ".repeat(80);
        let (window, _) = open_markdown_file(cx, "selection.md", &source).await;
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(480.), px(420.)));
        visual.run_until_parked();
        let page = visual
            .debug_bounds("markdown-document-content")
            .expect("page");
        let left = page.origin + gpui::point(px(40.), px(9.));
        let right = left + gpui::point(px(144.), px(0.));
        for (start, end) in [(left, right), (right, left)] {
            visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
            visual.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
            visual.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
            visual.run_until_parked();
            let toolbar = visual
                .debug_bounds("markdown-reader-selection")
                .expect("selection toolbar");
            let viewport = preview.read_with(visual, |view, _| view.scroll_handle.bounds());
            assert!(toolbar.is_contained_within(&viewport));
            assert!(toolbar.top() > left.y, "selection near top must flip below");
            assert!((toolbar.center().x - (left.x + right.x) / 2.).abs() < px(12.));
        }

        let first = left + gpui::point(px(0.), px(125.));
        let last = right + gpui::point(px(0.), px(176.));
        visual.simulate_mouse_down(first, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(last, Some(MouseButton::Left), Modifiers::default());
        visual.simulate_mouse_up(last, MouseButton::Left, Modifiers::default());
        visual.run_until_parked();
        let toolbar = visual
            .debug_bounds("markdown-reader-selection")
            .expect("multi-line toolbar");
        assert!(toolbar.bottom() < first.y);
        preview.update(visual, |view, cx| {
            view.scroll_by_amount(px(32.));
            cx.notify();
        });
        visual.run_until_parked();
        let moved = visual
            .debug_bounds("markdown-reader-selection")
            .expect("scrolled toolbar");
        assert!((toolbar.top() - moved.top() - px(32.)).abs() <= px(1.));
        visual.simulate_resize(gpui::size(px(360.), px(420.)));
        visual.run_until_parked();
        let resized = visual
            .debug_bounds("markdown-reader-selection")
            .expect("rewrapped selection");
        let viewport = preview.read_with(visual, |view, _| view.scroll_handle.bounds());
        assert!(resized.is_contained_within(&viewport));
        let expected = preview.read_with(visual, |view, _| {
            view.reader_selection
                .as_ref()
                .expect("selected text")
                .text
                .clone()
        });
        visual.simulate_click(
            gpui::point(resized.left() + resized.size.width / 4., resized.center().y),
            Modifiers::default(),
        );
        visual.run_until_parked();
        assert_eq!(
            visual.read_from_clipboard().and_then(|item| item.text()),
            Some(expected)
        );
    }

    #[gpui::test]
    async fn rendered_context_menu_includes_format_commands_on_active_and_inactive_blocks(
        cx: &mut TestAppContext,
    ) {
        let text = "First paragraph\n\nSecond paragraph";
        let (project, _, window) = markdown_workspace(cx, json!({"guide.md": text}), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let item = open_project_file(cx, &project, &window, "guide.md", None, true).await;
        let source = item.downcast::<Editor>().expect("source");
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1100.), px(980.)));
        visual.run_until_parked();
        let page = visual
            .debug_bounds("markdown-document-content")
            .expect("page");
        let left = page.origin + gpui::point(px(24.), px(8.));
        let right = left + gpui::point(px(60.), px(0.));
        visual.simulate_mouse_down(left, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(right, Some(MouseButton::Left), Default::default());
        visual.simulate_mouse_up(right, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let selected = preview.read_with(visual, |view, cx| {
            view.markdown
                .read(cx)
                .selected_source()
                .expect("selection")
                .to_owned()
        });
        let open = |visual: &mut VisualTestContext, position| {
            visual.simulate_mouse_move(position, None, Default::default());
            visual.simulate_mouse_down(position, MouseButton::Right, Default::default());
            visual.simulate_mouse_up(position, MouseButton::Right, Default::default());
            visual.run_until_parked();
            assert!(
                visual.debug_bounds("MENU_ITEM-Go to Definition").is_some(),
                "project commands missing at {position:?}"
            );
            let format = position + gpui::point(px(30.), px(16.));
            visual.simulate_mouse_move(format, None, Default::default());
            visual.executor().advance_clock(Duration::from_millis(400));
            visual.run_until_parked();
            visual
                .debug_bounds("MENU_ITEM-Bold")
                .expect("format submenu")
        };
        let bold = open(visual, left + gpui::point(px(14.), px(0.)));
        visual.simulate_click(bold.center(), Default::default());
        visual.run_until_parked();
        assert_eq!(
            source.read_with(visual, |editor, cx| editor.text(cx)),
            text.replacen(&selected, &format!("**{selected}**"), 1)
        );
        visual.executor().advance_clock(Duration::from_millis(300));
        visual.run_until_parked();
        preview.update_in(visual, |view, window, cx| {
            view.set_document_mode(MarkdownOpenMode::Write, window, cx)
        });
        visual.run_until_parked();
        let position = preview.read_with(visual, |view, cx| {
            view.writing
                .active_editor()
                .expect("writer")
                .read(cx)
                .last_bounds()
                .expect("bounds")
                .origin
                + gpui::point(px(24.), px(8.))
        });
        open(visual, position);
    }

    #[gpui::test]
    async fn rendered_context_menu_respects_read_only_followed_source(cx: &mut TestAppContext) {
        let text = "First paragraph\n\nSecond paragraph";
        let (project, workspace, window) =
            markdown_workspace(cx, json!({"guide.md": text}), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let item = open_project_file(cx, &project, &window, "guide.md", None, true).await;
        let source = item.downcast::<Editor>().expect("source");
        source.update(cx, |editor, _| editor.set_read_only(true));
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let preview = workspace.update_in(visual, |workspace, window, cx| {
            let preview = MarkdownPreviewView::create_following_markdown_view(
                workspace,
                source.clone(),
                window,
                cx,
            );
            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
            });
            preview
        });
        visual.simulate_resize(gpui::size(px(1100.), px(980.)));
        visual.run_until_parked();
        let page = visual
            .debug_bounds("markdown-document-content")
            .expect("page");
        let position = gpui::point(page.left() + px(36.), page.bottom() - px(8.));
        visual.simulate_mouse_move(position, None, Default::default());
        visual.simulate_mouse_down(position, MouseButton::Right, Default::default());
        visual.simulate_mouse_up(position, MouseButton::Right, Default::default());
        visual.run_until_parked();
        let definition = visual
            .debug_bounds("MENU_ITEM-Go to Definition")
            .expect("navigation");
        assert!(visual.debug_bounds("MENU_ITEM-Copy").is_some());
        assert!(
            definition.top() < position.y + px(12.),
            "editing commands appeared above navigation"
        );
        visual.simulate_click(definition.center(), Default::default());
        visual.run_until_parked();
        assert!(
            workspace.read_with(visual, |workspace, cx| workspace
                .active_item_as::<Editor>(cx))
                == Some(source.clone())
        );
        assert!(
            preview.read_with(visual, |view, _| view.writing.source.is_none()
                && !view.writing.owns_edits)
        );
        source.update(visual, |editor, cx| {
            assert!(editor.read_only(cx));
            assert_eq!(editor.text(cx), text);
            let index =
                MarkdownPreviewView::selected_source_index(editor, cx).expect("source index");
            assert!(index > "First paragraph\n\n".len());
        });
    }

    #[gpui::test]
    async fn rendered_context_menu_targets_selection_and_clicked_paragraph(
        cx: &mut TestAppContext,
    ) {
        let text = "First paragraph\n\nSecond paragraph";
        let (window, source) = open_markdown_file(cx, "menu.md", text).await;
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1080.), px(980.)));
        visual.run_until_parked();
        let page = visual
            .debug_bounds("markdown-document-content")
            .expect("page");
        let start = page.origin + gpui::point(px(24.), px(9.));
        let end = start + gpui::point(px(70.), px(0.));
        visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        visual.run_until_parked();
        let click = |visual: &mut VisualTestContext, position| {
            visual.simulate_mouse_move(position, None, Modifiers::default());
            visual.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
            visual.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
            visual.run_until_parked();
            for selector in [
                "MENU_ITEM-Go to Definition",
                "MENU_ITEM-Format Buffer",
                "MENU_ITEM-Copy",
                "MENU_ITEM-Paste",
            ] {
                assert!(
                    visual.debug_bounds(selector).is_some(),
                    "missing {selector}"
                );
            }
        };
        click(visual, start + gpui::point(px(15.), px(0.)));
        let copy = visual
            .debug_bounds("MENU_ITEM-Copy as Markdown")
            .expect("selection copy");
        visual.simulate_click(copy.center(), Modifiers::default());
        visual.run_until_parked();
        let copied = visual
            .read_from_clipboard()
            .and_then(|c| c.text())
            .expect("selected text");
        assert!(!copied.is_empty() && text.contains(&copied));
        preview.update_in(visual, |preview, window, cx| {
            preview.set_document_mode(MarkdownOpenMode::Write, window, cx)
        });
        visual.run_until_parked();
        let page = visual
            .debug_bounds("markdown-document-content")
            .expect("page");
        click(visual, gpui::point(start.x, page.bottom() - px(8.)));
        let paste = visual.debug_bounds("MENU_ITEM-Paste").expect("paste");
        visual.simulate_click(paste.center(), Modifiers::default());
        visual.run_until_parked();
        let edited = source.read_with(visual, |editor, cx| editor.text(cx));
        assert_ne!(edited, text);
        assert!(edited.starts_with("First paragraph\n\n"));
    }

    #[gpui::test]
    async fn document_reaches_last_line_and_returns_to_top(cx: &mut TestAppContext) {
        let contents = format!(
            "{}\n## Final section\n\nLast visible paragraph.",
            "### Heading\n\n正文内容。\n\n".repeat(32)
        );
        let (window, _) = open_markdown_file(cx, "long.md", &contents).await;
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        for (mode, height) in [
            (MarkdownOpenMode::Preview, 580.),
            (MarkdownOpenMode::Write, 360.),
        ] {
            visual.simulate_resize(gpui::size(px(720.), px(height)));
            visual.run_until_parked();
            preview.update_in(visual, |view, window, cx| {
                view.set_document_mode(mode, window, cx)
            });
            visual.run_until_parked();
            preview.update_in(visual, |view, window, cx| {
                view.scroll_to_bottom(&crate::ScrollToBottom, window, cx)
            });
            visual.run_until_parked();
            let pane = visual.debug_bounds("document-pane").expect("pane");
            let page = visual
                .debug_bounds("markdown-document-content")
                .expect("page");
            let viewport = preview.read_with(visual, |view, _| view.scroll_handle.bounds());
            assert!(
                viewport.bottom() <= pane.bottom() + px(1.),
                "scroll viewport {viewport:?} extends below pane {pane:?}"
            );
            assert!(
                page.bottom() <= pane.bottom() - px(8.),
                "last line clipped at {page:?} in {pane:?}"
            );
            let button = visual
                .debug_bounds("markdown-back-to-top")
                .expect("return to top");
            visual.simulate_click(button.center(), Modifiers::default());
            visual.run_until_parked();
            assert_eq!(
                preview.read_with(visual, |view, _| view.scroll_handle.offset().y),
                px(0.)
            );
            assert!(visual.debug_bounds("markdown-back-to-top").is_none());
        }
    }

    #[gpui::test]
    async fn markdown_source_returns_to_top_without_headings(cx: &mut TestAppContext) {
        let (window, _) =
            open_markdown_file(cx, "source-scroll.md", &"A paragraph.\n\n".repeat(90)).await;
        let preview = open_preview_for_active_editor(cx, &window);
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let source = preview.update_in(visual, |view, window, cx| {
            view.set_document_mode(MarkdownOpenMode::Source, window, cx);
            view.writing.source.clone().expect("source editor")
        });
        visual.run_until_parked();
        source.update_in(visual, |editor, window, cx| {
            editor.set_scroll_position(gpui::point(0., 70.), window, cx);
        });
        visual.run_until_parked();
        let button = visual
            .debug_bounds("markdown-back-to-top")
            .expect("source scroll action");
        visual.simulate_click(button.center(), Modifiers::default());
        visual.run_until_parked();
        source.update_in(visual, |editor, _, cx| {
            assert_eq!(editor.scroll_position(cx).y, 0.)
        });
    }

    #[gpui::test]
    async fn outline_rail_keeps_slow_diagonal_motion_inside_the_popup(cx: &mut TestAppContext) {
        let contents = (0..32)
            .map(|index| format!("## Chapter {index}\n\nText.\n\n"))
            .collect::<String>();
        let (window, _) = open_markdown_file(cx, "headings.md", &contents).await;
        open_preview_for_active_editor(cx, &window);
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        for width in [960., 480.] {
            cx.simulate_resize(gpui::size(px(width), px(620.)));
            cx.run_until_parked();
            let rail = cx
                .debug_bounds("markdown-outline-marks")
                .expect("rail")
                .center();
            cx.simulate_mouse_move(rail, None, Modifiers::default());
            cx.run_until_parked();
            let row = cx
                .debug_bounds("markdown-outline-row-0")
                .expect("open list")
                .center();
            for step in 1..=6 {
                let fraction = step as f32 / 6.;
                let position = gpui::point(
                    rail.x + (row.x - rail.x) * fraction,
                    rail.y + (row.y - rail.y) * fraction,
                );
                cx.simulate_mouse_move(position, None, Modifiers::default());
                cx.executor().advance_clock(Duration::from_millis(230));
                cx.run_until_parked();
                assert!(
                    cx.debug_bounds("markdown-outline-row-0").is_some(),
                    "width {width}, step {step}"
                );
            }
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(cx.debug_bounds("markdown-outline-row-0").is_none());
            cx.simulate_mouse_move(rail, None, Modifiers::default());
            cx.run_until_parked();
            assert!(cx.debug_bounds("markdown-outline-row-0").is_some());
            cx.simulate_mouse_move(gpui::point(px(2.), px(2.)), None, Modifiers::default());
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
            assert!(cx.debug_bounds("markdown-outline-row-0").is_none());
        }
    }

    #[gpui::test]
    async fn outline_rail_in_source_mode_navigates_shared_buffer(cx: &mut TestAppContext) {
        let contents = "# Overview\n\n~~~md\n# Example\n~~~\n\n## 第二节\n";
        let (project, _, window) =
            markdown_workspace(cx, json!({"source.md": contents}), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let item = open_project_file(cx, &project, &window, "source.md", None, true).await;
        let source = item.downcast::<Editor>().expect("source editor");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let rail = cx
            .debug_bounds("markdown-outline-marks")
            .expect("source outline")
            .center();
        cx.simulate_mouse_move(rail, None, Modifiers::default());
        cx.run_until_parked();
        let heading = cx
            .debug_bounds("markdown-outline-row-1")
            .expect("second heading")
            .center();
        assert!(cx.debug_bounds("markdown-outline-row-2").is_none());
        cx.simulate_click(heading, Modifiers::default());
        cx.run_until_parked();
        source.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(6, 3)
            );
        });
    }

    #[gpui::test]
    async fn outline_rail_opens_on_hover_and_jumps_to_duplicate_heading(cx: &mut TestAppContext) {
        let contents = format!(
            "# Guide\n\n## Details\n\n{}\n## Details\n",
            "line\n\n".repeat(100)
        );
        let (window, _) = open_markdown_file(cx, "guide.md", &contents).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let rail = cx
            .debug_bounds("markdown-outline-marks")
            .expect("rail")
            .center();
        cx.simulate_mouse_move(rail, None, Modifiers::default());
        cx.run_until_parked();
        let last = cx
            .debug_bounds("markdown-outline-row-2")
            .expect("second Details")
            .center();
        cx.simulate_click(last, Modifiers::default());
        cx.run_until_parked();
        preview.read_with(cx, |preview, _| {
            assert_eq!(preview.outline.active, 2);
            assert!(preview.scroll_handle.offset().y < px(0.));
        });
    }

    #[gpui::test]
    async fn preview_tab_tooltip_matches_source_file_path(cx: &mut TestAppContext) {
        let (project, _, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "docs": {
                    "guide.md": "# Guide"
                }
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let source_item =
            open_project_file(cx, &project, &multi_workspace, "docs/guide.md", None, true).await;
        let source_editor = cx.update(|cx| source_item.act_as::<Editor>(cx).unwrap());
        let preview = open_preview_for_active_editor(cx, &multi_workspace);

        let source_tooltip = source_editor.read_with(cx, |editor, cx| editor.tab_tooltip_text(cx));
        assert!(source_tooltip.is_some());
        assert_eq!(
            preview.read_with(cx, |preview, cx| preview.tab_tooltip_text(cx)),
            source_tooltip
        );
    }

    #[gpui::test]
    async fn preview_tabs_for_files_with_the_same_name_show_their_directory(
        cx: &mut TestAppContext,
    ) {
        let (project, _, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "docs": { "README.md": "# Docs\n" },
                "guide": { "README.md": "# Guide\n" },
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        open_project_file(cx, &project, &multi_workspace, "docs/README.md", None, true).await;
        let docs_preview = open_preview_for_active_editor(cx, &multi_workspace);
        open_project_file(
            cx,
            &project,
            &multi_workspace,
            "guide/README.md",
            None,
            true,
        )
        .await;
        open_preview_for_active_editor(cx, &multi_workspace);
        cx.run_until_parked();

        assert_eq!(
            docs_preview.read_with(cx, |preview, cx| preview.tab_content_text(0, cx)),
            "Preview README.md"
        );

        let mut preview_titles = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let items = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .read(cx)
                    .items()
                    .map(|item| item.boxed_clone())
                    .collect::<Vec<_>>();
                let details = workspace::tab_details(&items, window, cx);
                items
                    .iter()
                    .zip(details)
                    .filter(|(item, _)| item.downcast::<MarkdownPreviewView>().is_some())
                    .map(|(item, detail)| item.tab_content_text(detail, cx).to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap();
        preview_titles.sort();

        assert_eq!(
            preview_titles,
            [
                format!("Preview {}", path!("docs/README.md")),
                format!("Preview {}", path!("guide/README.md")),
            ]
        );
    }

    #[gpui::test]
    async fn preview_suggests_source_file_name_for_file_outside_the_project(
        cx: &mut TestAppContext,
    ) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx, json!({}), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_tree(path!("/outside"), json!({ "README.md": "# Readme\n" }))
            .await;
        multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_abs_path(
                        PathBuf::from(path!("/outside/README.md")),
                        OpenOptions {
                            visible: Some(OpenVisible::None),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        let preview = open_preview_for_active_editor(cx, &multi_workspace);

        assert_eq!(
            preview.read_with(cx, |preview, cx| preview.suggested_filename(cx)),
            "README.md"
        );
    }

    #[gpui::test]
    fn resetting_persisted_font_size_preserves_unrelated_settings(cx: &mut App) {
        let settings_store = settings::SettingsStore::test(cx);
        cx.set_global(settings_store);
        let without_markdown_preview = "{\n  \"buffer_font_size\": 14\n}\n".to_string();
        assert_eq!(
            cx.global::<settings::SettingsStore>()
                .new_text_for_update(without_markdown_preview.clone(), reset_persisted_font_size)
                .unwrap(),
            without_markdown_preview
        );

        let updated = cx
            .global::<settings::SettingsStore>()
            .new_text_for_update(
                r#"{"markdown_preview":{"font_size":18,"open_markdown_files_in_preview":true}}"#
                    .into(),
                reset_persisted_font_size,
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&updated).unwrap(),
            json!({"markdown_preview": {"open_markdown_files_in_preview": true}})
        );
    }

    #[gpui::test]
    fn resolves_workspace_absolute_preview_image_path_and_rejects_missing(cx: &mut App) {
        let tree = TempTree::new(json!({
            "docs": {},
            "test_image.png": "mock data"
        }));
        let workspace_directory = tree.path();
        let base_directory = markdown_fixture_directory(&tree);
        let image_file = workspace_directory.join("test_image.png");

        for workspace_root_relative_path in ["/test_image.png", "\\test_image.png"] {
            let resolved = resolve_preview_image(
                workspace_root_relative_path,
                Some(&base_directory),
                Some(workspace_directory),
                None,
                None,
                PathStyle::local(),
                cx,
            );
            assert_resolved_preview_image_path(resolved, image_file.as_path());
        }

        let missing = resolve_preview_image(
            "/missing_image.png",
            Some(&base_directory),
            Some(workspace_directory),
            None,
            None,
            PathStyle::local(),
            cx,
        );
        assert!(missing.is_none());

        let outside_tree = TempTree::new(json!({ "outside.svg": "mock data" }));
        let outside_image = outside_tree.path().join("outside.svg");
        for workspace_root_prefix in ["/", "\\"] {
            let outside_workspace = resolve_preview_image(
                &format!("{workspace_root_prefix}{}", outside_image.display()),
                Some(&base_directory),
                Some(workspace_directory),
                None,
                None,
                PathStyle::local(),
                cx,
            );
            assert!(outside_workspace.is_none());
        }
    }

    #[gpui::test]
    async fn resolves_remote_preview_image_through_project(cx: &mut TestAppContext) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let worktree = project.update(cx, |project, cx| {
            project.add_test_remote_worktree("/remote/project", cx)
        });
        let source_project_path = ProjectPath {
            worktree_id: worktree.read_with(cx, |worktree, _cx| worktree.id()),
            path: rel_path("docs/readme.md").into(),
        };

        let resolved = cx.update(|cx| {
            resolve_preview_image(
                "images/example.png",
                Some(Path::new("/remote/project/docs")),
                Some(Path::new("/remote/project")),
                Some(&project),
                Some(&source_project_path),
                PathStyle::local(),
                cx,
            )
        });
        assert!(matches!(resolved, Some(ImageSource::Custom(_))));

        let outside_worktree = cx.update(|cx| {
            resolve_preview_image(
                "../../outside/example.png",
                Some(Path::new("/remote/project/docs")),
                Some(Path::new("/remote/project")),
                Some(&project),
                Some(&source_project_path),
                PathStyle::local(),
                cx,
            )
        });
        assert!(outside_worktree.is_none());
    }

    #[gpui::test]
    async fn resolves_remote_preview_image_with_different_client_path_style(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let worktree = project.update(cx, |project, cx| {
            project.add_test_remote_worktree("/remote/project", cx)
        });
        let source_project_path = ProjectPath {
            worktree_id: worktree.read_with(cx, |worktree, _cx| worktree.id()),
            path: rel_path("docs/readme.md").into(),
        };

        let resolved = cx.update(|cx| {
            resolve_preview_image(
                "images/example.png",
                Some(Path::new("/remote/project/docs")),
                Some(Path::new("/remote/project")),
                Some(&project),
                Some(&source_project_path),
                PathStyle::Windows,
                cx,
            )
        });

        assert!(matches!(resolved, Some(ImageSource::Custom(_))));
        let project_path = cx.update(|cx| {
            resolve_project_path_for_preview_image(
                "images/example.png",
                None,
                &source_project_path,
                &project,
                cx,
            )
        });
        assert_eq!(
            project_path
                .expect("image should resolve within the remote worktree")
                .path,
            rel_path("docs/images/example.png").into()
        );
    }

    #[gpui::test]
    async fn resolves_workspace_relative_remote_image_in_source_worktree(cx: &mut TestAppContext) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let source_worktree = project.update(cx, |project, cx| {
            project.add_test_remote_worktree("/remote/other", cx);
            project.add_test_remote_worktree("/remote/project", cx)
        });
        let source_project_path = ProjectPath {
            worktree_id: source_worktree.read_with(cx, |worktree, _cx| worktree.id()),
            path: rel_path("docs/readme.md").into(),
        };

        let resolved = cx.update(|cx| {
            resolve_preview_image(
                "/images/root.png",
                Some(Path::new("/remote/project/docs")),
                Some(Path::new("/remote/other")),
                Some(&project),
                Some(&source_project_path),
                PathStyle::Windows,
                cx,
            )
        });
        assert!(matches!(resolved, Some(ImageSource::Custom(_))));

        let project_path = cx.update(|cx| {
            resolve_project_path_for_preview_image(
                "/images/root.png",
                Some("images/root.png"),
                &source_project_path,
                &project,
                cx,
            )
        });
        assert_eq!(
            project_path,
            Some(ProjectPath {
                worktree_id: source_project_path.worktree_id,
                path: rel_path("images/root.png").into(),
            })
        );
    }

    #[gpui::test]
    async fn opens_preview_file_links_at_positions(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "docs": {"guide.txt": "alpha\nbeta\ngamma\n"},
                "src": {"main.rs": "first\nsecond\nthird\n"}
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        register_markdown_language(&project, cx);
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "../src/main.rs:2:4".into(),
                None,
                Some(PathBuf::from(path!("/project/docs"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("file should be open in an editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(1, 3)
            );
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "../src/main.rs".into(),
                Some("L3".into()),
                Some(PathBuf::from(path!("/project/docs"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(2, 0)
            );
        });

        // `guide.txt:2` must open the sibling file at line 2 despite `guide.txt:` being a valid URI scheme prefix.
        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "guide.txt:2".into(),
                None,
                Some(PathBuf::from(path!("/project/docs"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let guide_editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("guide.txt should be open in an editor")
        });
        guide_editor.update_in(cx, |editor, window, cx| {
            let file_path = editor
                .buffer()
                .read(cx)
                .as_singleton()
                .and_then(|buffer| buffer.read(cx).file().map(|file| file.path().clone()))
                .expect("opened editor should have a file");
            assert_eq!(file_path.as_ref(), rel_path("docs/guide.txt"));
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(1, 0)
            );
        });

        // An unresolved link must not open an unrelated file that merely shares its trailing path components.
        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "main.rs:2".into(),
                None,
                Some(PathBuf::from(path!("/project/docs"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(cx.opened_url().as_deref(), Some("main.rs:2"));
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(2, 0),
                "broken link must not move the cursor in a suffix-matching file"
            );
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "tel:123".into(),
                None,
                Some(PathBuf::from(path!("/project/docs"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some("tel:123"));
    }

    #[gpui::test]
    async fn opens_markdown_links_in_preview(cx: &mut TestAppContext) {
        init_test(cx);

        let mut notes = String::from("# Notes\n\nintro\n\n");
        for _ in 0..100 {
            notes.push_str("filler line\n\n");
        }
        notes.push_str("## Target Section\n\nfound it\n");

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "notes.md": notes,
                "other.md": "# Other\n\nshort\n",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        register_markdown_language(&project, cx);
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md".into(),
                Some("target-section".into()),
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let preview = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<Editor>(cx).count(),
                0,
                "markdown links must not open raw editors"
            );
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<MarkdownPreviewView>())
                .expect("notes.md should open in a Markdown preview")
        });
        assert_eq!(
            preview_source_path(cx, &preview).as_ref(),
            rel_path("notes.md")
        );
        let heading_scroll_offset =
            preview.read_with(cx, |preview, _| preview.scroll_handle.offset());
        assert!(
            heading_scroll_offset.y < px(0.),
            "preview should scroll down to the linked heading, got {heading_scroll_offset:?}"
        );

        let preview_editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });
        preview_editor.update_in(cx, |editor, _, cx| {
            let end = editor.buffer().read(cx).snapshot(cx).len();
            editor.edit([(end..end, "\nappended\n")], cx);
        });
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert_eq!(
            preview.read_with(cx, |preview, _| preview.scroll_handle.offset()),
            heading_scroll_offset,
            "reparsing after an edit must not replay the consumed heading scroll"
        );

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md".into(),
                None,
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<MarkdownPreviewView>(cx).count(),
                1
            );
            assert_eq!(
                workspace.active_item(cx).map(|item| item.item_id()),
                Some(preview.entity_id())
            );
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md:105:1".into(),
                None,
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<Editor>(cx).count(),
                0,
                "a position on a markdown link must not open a raw editor"
            );
            assert_eq!(
                workspace.active_item(cx).map(|item| item.item_id()),
                Some(preview.entity_id())
            );
        });
        preview_editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(104, 0)
            );
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md".into(),
                Some("L3".into()),
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<Editor>(cx).count(),
                0,
                "an `#L<row>` fragment on a markdown link must not open a raw editor"
            );
            assert_eq!(
                workspace.active_item(cx).map(|item| item.item_id()),
                Some(preview.entity_id())
            );
        });
        preview_editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(2, 0)
            );
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "other.md".into(),
                Some("missing-heading".into()),
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let other_preview = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<MarkdownPreviewView>(cx).count(),
                2
            );
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<MarkdownPreviewView>())
                .expect("other.md should open in a Markdown preview")
        });
        assert_eq!(
            preview_source_path(cx, &other_preview).as_ref(),
            rel_path("other.md")
        );
        assert_eq!(
            other_preview
                .read_with(cx, |preview, _| preview.scroll_handle.offset())
                .y,
            px(0.),
            "a dead anchor must open the document at the top"
        );

        cx.simulate_modifiers_change(Modifiers::alt());
        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md:5:3".into(),
                None,
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        cx.simulate_modifiers_change(Modifiers::default());

        let raw_editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("alt-click should open the raw editor")
        });
        raw_editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(4, 2)
            );
        });

        preview.read_with(cx, |preview, _| {
            assert_eq!(
                preview
                    .active_editor
                    .as_ref()
                    .map(|state| state.editor.clone()),
                Some(raw_editor.clone())
            );
        });
    }

    #[gpui::test]
    async fn scrolls_position_link_in_newly_created_preview(cx: &mut TestAppContext) {
        init_test(cx);

        let mut notes = String::from("# Notes\n\nintro\n\n");
        for _ in 0..100 {
            notes.push_str("filler line\n\n");
        }
        notes.push_str("## Target Section\n\nfound it\n");

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ "notes.md": notes }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        register_markdown_language(&project, cx);
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        multi_workspace.update_in(cx, |_, window, cx| {
            open_preview_url(
                "notes.md:180:1".into(),
                None,
                Some(PathBuf::from(path!("/project"))),
                None,
                &workspace_weak,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let preview = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<Editor>(cx).count(),
                0,
                "a position on a markdown link must not open a raw editor"
            );
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<MarkdownPreviewView>())
                .expect("notes.md should open in a Markdown preview")
        });
        assert_eq!(
            preview_source_path(cx, &preview).as_ref(),
            rel_path("notes.md")
        );
        let preview_editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });
        preview_editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(179, 0)
            );
        });
        let scroll_offset = preview.read_with(cx, |preview, _| preview.scroll_handle.offset());
        assert!(
            scroll_offset.y < px(0.),
            "a new preview should scroll down to the linked position, got {scroll_offset:?}"
        );
    }

    #[gpui::test]
    async fn preview_does_not_offer_read_only_toggle(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/dir"), json!({ "notes.md": "# Notes\n" }))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/notes.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let editor = workspace
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.act_as::<Editor>(cx))
                    .unwrap();
                let preview = workspace.update(cx, |workspace, cx| {
                    MarkdownPreviewView::create_markdown_view(workspace, editor.clone(), window, cx)
                });

                assert_eq!(preview.read_only_toggle_buffer(cx), None);
                preview.toggle_read_only(window, cx);
                assert_eq!(
                    editor.read(cx).capability(cx),
                    language::Capability::ReadWrite
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn toggles_task_checkbox_and_saves_when_preview_is_active(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "todo.md": "- [ ] Finish work\n"
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/todo.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let preview = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let editor: Entity<Editor> = workspace
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.act_as::<Editor>(cx))
                    .unwrap();

                workspace.update(cx, |workspace, cx| {
                    let preview = MarkdownPreviewView::create_markdown_view(
                        workspace,
                        editor.clone(),
                        window,
                        cx,
                    );
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    preview
                })
            })
            .unwrap();
        cx.run_until_parked();

        let save_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace: Entity<Workspace> = multi_workspace.workspace().clone();
                assert!(preview.read(cx).focus_handle.contains_focused(window, cx));
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.toggle_task(&parsed, 2..5, true, window, cx);
                });

                workspace.update(cx, |workspace: &mut Workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();

        save_task.await.unwrap();
        cx.run_until_parked();

        assert_eq!(
            app_state
                .fs
                .load(path!("/dir/todo.md").as_ref())
                .await
                .unwrap(),
            "- [x] Finish work\n"
        );
    }

    #[gpui::test]
    async fn preview_uses_buffer_contents_instead_of_diff_contents(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "note.md": "new\n"
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/note.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let preview = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let editor: Entity<Editor> = workspace
                        .active_item(cx)
                        .and_then(|item| item.act_as::<Editor>(cx))
                        .unwrap();
                    let buffer = editor.read(cx).buffer().read(cx).as_singleton().unwrap();
                    let diff = cx.new(|cx| {
                        BufferDiff::new_with_base_text(
                            "old\n",
                            &buffer.read(cx).text_snapshot(),
                            cx,
                        )
                    });
                    let multibuffer = editor.read(cx).buffer().clone();
                    multibuffer.update(cx, |multibuffer, cx| {
                        multibuffer.add_diff(diff, cx);
                        multibuffer.set_all_diff_hunks_expanded(cx);
                    });

                    let diff_text = multibuffer.read(cx).snapshot(cx).text();
                    assert!(diff_text.contains("old"));
                    assert!(diff_text.contains("new"));

                    let preview =
                        MarkdownPreviewView::create_markdown_view(workspace, editor, window, cx);
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    preview
                })
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            preview.read_with(cx, |preview, cx| preview
                .markdown
                .read(cx)
                .source()
                .to_string()),
            "new\n"
        );
    }

    #[gpui::test]
    async fn force_closing_preview_preserves_source_editor_changes(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "todo.md": "- [ ] Finish work\n"
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/todo.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let (preview, editor) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let editor: Entity<Editor> = workspace
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.act_as::<Editor>(cx))
                    .unwrap();

                let preview = workspace.update(cx, |workspace, cx| {
                    let preview = MarkdownPreviewView::create_markdown_view(
                        workspace,
                        editor.clone(),
                        window,
                        cx,
                    );
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    preview
                });

                (preview, editor)
            })
            .unwrap();
        cx.run_until_parked();

        multi_workspace
            .update(cx, |_, window, cx| {
                assert!(preview.read(cx).focus_handle.contains_focused(window, cx));
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.toggle_task(&parsed, 2..5, true, window, cx);
                });
            })
            .unwrap();

        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.buffer().read(cx).read(cx).text()),
            "- [x] Finish work\n"
        );

        let close_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.close_item_by_id(preview.entity_id(), SaveIntent::Skip, window, cx)
                    })
                })
            })
            .unwrap();

        close_task.await.unwrap();
        cx.run_until_parked();

        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.buffer().read(cx).read(cx).text()),
            "- [x] Finish work\n"
        );
    }

    #[gpui::test]
    async fn double_click_editor_and_preview_tabs(cx: &mut TestAppContext) {
        let (multi_workspace, _) = open_markdown_file(cx, "note.md", "# Note\n").await;
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        click_tab_menu_target(cx, "TAB-0", MouseButton::Left, 2);

        let preview = open_preview_for_active_editor(cx, &multi_workspace);
        click_tab_menu_target(cx, "TAB-1", MouseButton::Left, 2);
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                let pane = multi_workspace.workspace().read(cx).active_pane().read(cx);
                assert_eq!(pane.active_item().unwrap().item_id(), preview.entity_id());
                assert_eq!(pane.preview_item_id(), None);
            })
            .unwrap();
    }

    #[gpui::test]
    async fn tab_context_menu_targets_inactive_items(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({ "plain.txt": "Plain", "note.md": "# Note", "other.md": "# Other" }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        open_project_file(cx, &project, &multi_workspace, "plain.txt", None, true).await;
        let editor = open_project_file(cx, &project, &multi_workspace, "note.md", None, true)
            .await
            .downcast::<Editor>()
            .unwrap();
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let other_pane = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.split_pane(pane.clone(), workspace::SplitDirection::Right, window, cx)
                })
            })
            .unwrap();
        let other_editor = open_project_file(
            cx,
            &project,
            &multi_workspace,
            "other.md",
            Some(&other_pane),
            true,
        )
        .await
        .downcast::<Editor>()
        .unwrap();
        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        pane.update_in(cx, |pane, window, cx| {
            assert_eq!(pane.index_for_item(&editor), Some(1));
            pane.activate_item(0, false, false, window, cx);
        });
        click_tab_menu_target(cx, "TAB-1", MouseButton::Right, 1);
        click_tab_menu_target(cx, "MENU_ITEM-Open Markdown Preview", MouseButton::Left, 1);
        cx.run_until_parked();
        let preview = cx.update(|_, cx| {
            assert_eq!(workspace.read(cx).active_pane(), &pane);
            let preview = pane
                .read(cx)
                .active_item()
                .unwrap()
                .downcast::<MarkdownPreviewView>()
                .unwrap();
            assert_eq!(
                preview.read(cx).active_editor.as_ref().unwrap().editor,
                editor
            );
            preview
        });
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.remove_item(editor.entity_id(), false, false, window, cx);
                assert_eq!(pane.index_for_item(&preview), Some(1));
                pane.activate_item(0, false, false, window, cx);
            });
            workspace.update(cx, |workspace, cx| {
                assert!(workspace.activate_item(&other_editor, true, true, window, cx));
            });
        });
        click_tab_menu_target(cx, "TAB-1", MouseButton::Right, 1);
        click_tab_menu_target(cx, "MENU_ITEM-Show Source", MouseButton::Left, 1);
        cx.run_until_parked();
        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);
        cx.update(|_, cx| {
            assert_eq!(
                workspace.read(cx).pane_for_item_id(editor.entity_id()),
                Some(pane)
            );
            assert_eq!(
                other_pane.read(cx).active_item().unwrap().item_id(),
                other_editor.entity_id()
            );
        });
    }

    #[gpui::test]
    async fn splitting_preview_clones_into_new_pane(cx: &mut TestAppContext) {
        let (multi_workspace, _) = open_markdown_file(cx, "note.md", "# Note\n\nBody text\n").await;
        let _preview = open_preview_for_active_editor(cx, &multi_workspace);
        cx.run_until_parked();

        let new_pane = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.split_and_clone(
                        workspace.active_pane().clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        new_pane.read_with(cx, |pane, _| {
            assert!(
                pane.active_item()
                    .and_then(|item| item.downcast::<MarkdownPreviewView>())
                    .is_some(),
                "splitting a preview should clone it into a new pane"
            );
        });
    }

    #[gpui::test]
    async fn go_back_returns_to_preview_after_opening_another_file(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({ "note.md": "# Note\n", "other.txt": "Other File\n" }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));

        open_project_file(cx, &project, &multi_workspace, "note.md", None, true).await;
        let preview = open_preview_for_active_editor(cx, &multi_workspace);
        open_project_file(cx, &project, &multi_workspace, "other.txt", None, true).await;

        let go_back = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let pane = workspace.active_pane().downgrade();
                    workspace.go_back(pane, window, cx)
                })
            })
            .unwrap();

        go_back.await.unwrap();
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<MarkdownPreviewView>(cx),
                Some(preview.clone()),
                "going back should return to the preview"
            );
        });
    }

    #[gpui::test]
    async fn close_and_return_to_editor_closes_preview_and_focuses_source_editor(
        cx: &mut TestAppContext,
    ) {
        let (multi_workspace, editor) =
            open_markdown_file(cx, "note.md", "# Note\n\nBody text\n").await;
        let preview = open_preview_for_active_editor(cx, &multi_workspace);
        cx.run_until_parked();

        dispatch_close_and_return_to_editor(cx, &multi_workspace, &preview);
        cx.run_until_parked();

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);
    }

    #[gpui::test]
    async fn close_and_return_to_editor_reopens_source_editor_when_editor_tab_was_closed(
        cx: &mut TestAppContext,
    ) {
        let (multi_workspace, editor) = open_markdown_file(cx, "note.md", "# Note\n").await;
        let preview = open_preview_for_active_editor(cx, &multi_workspace);
        cx.run_until_parked();

        let close_editor_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.close_item_by_id(editor.entity_id(), SaveIntent::Skip, window, cx)
                    })
                })
            })
            .unwrap();
        close_editor_task.await.unwrap();
        cx.run_until_parked();

        multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert!(
                    preview.read(cx).focus_handle.contains_focused(window, cx),
                    "preview should remain focused after closing the source editor tab"
                );
                assert!(
                    workspace
                        .items_of_type::<Editor>(cx)
                        .all(|open_editor| open_editor != editor),
                    "source editor should no longer be open in any pane"
                );
                assert_eq!(
                    workspace.items_of_type::<MarkdownPreviewView>(cx).count(),
                    1
                );
            })
            .unwrap();

        dispatch_close_and_return_to_editor(cx, &multi_workspace, &preview);
        cx.run_until_parked();

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);
    }

    #[gpui::test]
    async fn close_and_return_to_editor_returns_to_source_when_auto_preview_is_enabled(
        cx: &mut TestAppContext,
    ) {
        let (project, workspace, multi_workspace) =
            markdown_workspace(cx, json!({ "note.md": "# Note\n" }), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));

        open_project_file(cx, &project, &multi_workspace, "note.md", None, true).await;

        let preview = cx.update(|cx| {
            assert_eq!(workspace.read(cx).items_of_type::<Editor>(cx).count(), 0);
            workspace
                .read(cx)
                .active_item_as::<MarkdownPreviewView>(cx)
                .unwrap()
        });
        let editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });

        dispatch_close_and_return_to_editor(cx, &multi_workspace, &preview);
        cx.run_until_parked();

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);
    }

    #[gpui::test]
    async fn reordering_editor_tab_after_returning_to_editor_does_not_reopen_preview(
        cx: &mut TestAppContext,
    ) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({ "note.md": "# Note\n", "plain.txt": "plain" }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));

        open_project_file(cx, &project, &multi_workspace, "plain.txt", None, false).await;
        open_project_file(cx, &project, &multi_workspace, "note.md", None, true).await;

        let preview = cx.update(|cx| {
            workspace
                .read(cx)
                .active_item_as::<MarkdownPreviewView>(cx)
                .unwrap()
        });
        let editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });

        dispatch_close_and_return_to_editor(cx, &multi_workspace, &preview);
        cx.run_until_parked();

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);

        let pane = cx.update(|cx| workspace.read(cx).active_pane().clone());
        let (editor_index_before_move, destination_index) = cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.items_len(), 2);
            let editor_index = pane.index_for_item(&editor).unwrap();
            let other_index = if editor_index == 0 { 1 } else { 0 };
            (editor_index, other_index)
        });
        multi_workspace
            .update(cx, |_, window, cx| {
                workspace::move_item(
                    &pane,
                    &pane,
                    editor.entity_id(),
                    destination_index,
                    true,
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let editor_index_after_move = pane.read(cx).index_for_item(&editor).unwrap();
            assert_ne!(editor_index_after_move, editor_index_before_move);
        });

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);
    }

    #[gpui::test]
    async fn moving_editor_tab_to_new_pane_after_returning_to_editor_does_not_reopen_preview(
        cx: &mut TestAppContext,
    ) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({ "note.md": "# Note\n", "plain.txt": "plain" }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));

        open_project_file(cx, &project, &multi_workspace, "plain.txt", None, false).await;
        open_project_file(cx, &project, &multi_workspace, "note.md", None, true).await;

        let preview = cx.update(|cx| {
            workspace
                .read(cx)
                .active_item_as::<MarkdownPreviewView>(cx)
                .unwrap()
        });
        let editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });

        dispatch_close_and_return_to_editor(cx, &multi_workspace, &preview);
        cx.run_until_parked();

        assert_editor_is_active_and_focused(cx, &multi_workspace, &editor);
        assert_no_markdown_preview_items(cx, &multi_workspace);

        let pane_1 = cx.update(|cx| workspace.read(cx).active_pane().clone());
        let pane_2 = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.split_pane(pane_1.clone(), SplitDirection::Right, window, cx)
                })
            })
            .unwrap();
        multi_workspace
            .update(cx, |_, window, cx| {
                workspace::move_item(&pane_1, &pane_2, editor.entity_id(), 0, false, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        assert_no_markdown_preview_items(cx, &multi_workspace);
    }

    #[gpui::test]
    async fn preview_serialized_path_updates_when_source_file_is_renamed(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "todo.md": "![image](image.png)\n",
                    "subdir": {},
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let open_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let worktree_id = workspace
                        .project()
                        .read(cx)
                        .worktrees(cx)
                        .next()
                        .unwrap()
                        .read(cx)
                        .id();
                    workspace.open_path((worktree_id, rel_path("todo.md")), None, true, window, cx)
                })
            })
            .unwrap();
        open_task.await.unwrap();
        cx.run_until_parked();

        let (preview, project, workspace_id) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.set_random_database_id();
                    let workspace_id = workspace.database_id().unwrap();
                    let project = workspace.project().clone();
                    let editor: Entity<Editor> = workspace
                        .active_item(cx)
                        .and_then(|item| item.act_as::<Editor>(cx))
                        .unwrap();
                    let preview =
                        MarkdownPreviewView::create_markdown_view(workspace, editor, window, cx);
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    (preview, project, workspace_id)
                })
            })
            .unwrap();
        let workspace_serialization_tasks = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.flush_all_serialization(window, cx)
            })
            .unwrap();
        for task in workspace_serialization_tasks {
            task.await;
        }

        let serialize_task = multi_workspace
            .update(cx, |multi_workspace, _window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    preview
                        .update(cx, |preview, cx| {
                            preview.serialize(workspace, cx.entity_id().as_u64(), false, cx)
                        })
                        .unwrap()
                })
            })
            .unwrap();
        serialize_task.await.unwrap();

        assert_eq!(
            saved_preview_path(cx, preview.entity_id().as_u64(), workspace_id),
            PathBuf::from(path!("/dir/todo.md"))
        );

        let (entry_id, worktree_id, destination_path) = preview.read_with(cx, |preview, cx| {
            let editor = &preview.active_editor.as_ref().unwrap().editor;
            let buffer = editor.read(cx).buffer().read(cx).as_singleton().unwrap();
            let buffer = buffer.read(cx);
            let file = buffer.file().unwrap();
            let worktree_id = file.worktree_id(cx);
            let source_path = file.path();
            let mut destination_path = source_path.to_rel_path_buf();
            destination_path.pop();
            destination_path.push(rel_path("subdir/renamed.md"));
            let worktree = project.read(cx).worktree_for_id(worktree_id, cx).unwrap();
            let entry_id = worktree.read(cx).entry_for_path(source_path).unwrap().id;
            (
                entry_id,
                worktree_id,
                destination_path.as_rel_path().into_arc(),
            )
        });
        project
            .update(cx, |project, cx| {
                project.rename_entry(entry_id, (worktree_id, destination_path).into(), cx)
            })
            .await
            .unwrap();
        wait_for_preview_serialization(cx).await;

        assert_eq!(
            preview.read_with(cx, |preview, _| preview.base_directory.clone()),
            Some(PathBuf::from(path!("/dir/subdir")))
        );
        assert_eq!(
            saved_preview_path(cx, preview.entity_id().as_u64(), workspace_id),
            PathBuf::from(path!("/dir/subdir/renamed.md"))
        );
    }

    #[gpui::test]
    async fn follow_preview_serialized_path_updates_when_followed_editor_changes(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "a.md": "# A\n",
                    "b.md": "# B\n",
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let worktree_id = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .unwrap()
                    .read(cx)
                    .id()
            })
            .unwrap();

        let open_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path((worktree_id, rel_path("a.md")), None, true, window, cx)
                })
            })
            .unwrap();
        let opened_item = open_task.await.unwrap();
        cx.run_until_parked();
        let editor_a = cx.update(|cx| opened_item.act_as::<Editor>(cx).unwrap());

        let open_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path((worktree_id, rel_path("b.md")), None, true, window, cx)
                })
            })
            .unwrap();
        let opened_item = open_task.await.unwrap();
        cx.run_until_parked();
        let editor_b = cx.update(|cx| opened_item.act_as::<Editor>(cx).unwrap());
        let editor_b_path = editor_source_path(cx, &editor_b);
        assert_eq!(editor_b_path.as_ref(), rel_path("b.md"));

        let (preview, workspace_id) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.set_random_database_id();
                    let workspace_id = workspace.database_id().unwrap();
                    let preview = MarkdownPreviewView::create_following_markdown_view(
                        workspace, editor_a, window, cx,
                    );
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    (preview, workspace_id)
                })
            })
            .unwrap();
        let workspace_serialization_tasks = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.flush_all_serialization(window, cx)
            })
            .unwrap();
        for task in workspace_serialization_tasks {
            task.await;
        }
        wait_for_preview_serialization(cx).await;

        let serialize_task = multi_workspace
            .update(cx, |multi_workspace, _window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    preview
                        .update(cx, |preview, cx| {
                            preview.serialize(workspace, cx.entity_id().as_u64(), false, cx)
                        })
                        .unwrap()
                })
            })
            .unwrap();
        serialize_task.await.unwrap();

        assert_eq!(
            saved_preview_path(cx, preview.entity_id().as_u64(), workspace_id),
            PathBuf::from(path!("/dir/a.md"))
        );

        multi_workspace
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    preview.set_editor(editor_b, window, cx);
                });
            })
            .unwrap();
        wait_for_preview_serialization(cx).await;

        let followed_path = preview_source_path(cx, &preview);
        assert_eq!(followed_path.as_ref(), rel_path("b.md"));

        assert_eq!(
            saved_preview_path(cx, preview.entity_id().as_u64(), workspace_id),
            PathBuf::from(path!("/dir/b.md")),
            "a Follow preview should persist the source editor it most recently followed"
        );
    }

    #[gpui::test]
    async fn default_preview_stays_bound_to_invoking_editor_across_splits(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "todo.md": "- [ ] Finish work\n"
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/todo.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let (preview, second_editor) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let first_editor: Entity<Editor> = workspace
                        .active_item(cx)
                        .and_then(|item| item.act_as::<Editor>(cx))
                        .unwrap();
                    let buffer = first_editor
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .as_singleton()
                        .unwrap();
                    let project = workspace.project().clone();

                    let second_editor =
                        cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                    let new_pane = workspace.split_pane(
                        workspace.active_pane().clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    new_pane.update(cx, |pane, cx| {
                        pane.add_item(
                            Box::new(second_editor.clone()),
                            true,
                            true,
                            None,
                            window,
                            cx,
                        )
                    });

                    let preview = MarkdownPreviewView::create_markdown_view(
                        workspace,
                        second_editor.clone(),
                        window,
                        cx,
                    );
                    new_pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    (preview, second_editor)
                })
            })
            .unwrap();
        cx.run_until_parked();

        let bound_editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });
        assert_eq!(
            bound_editor, second_editor,
            "a Default preview must stay bound to the editor it was opened from, not another \
             editor that happens to share the same buffer in a different split"
        );
    }

    #[gpui::test]
    async fn test_markdown_preview_theme_overrides_editor_theme(cx: &mut TestAppContext) {
        use gpui::{Background, point};
        use theme::{ActiveTheme as _, ThemeRegistry};

        let long_code_line = "x".repeat(300);
        let wide_table_headers = " w |".repeat(60);
        let wide_table_separators = " --- |".repeat(60);
        let contents = format!(
            "---\n\
             MetaKey: MetaValue\n\
             ---\n\n\
             | a | b |{wide_table_headers}\n\
             | --- | --- |{wide_table_separators}\n\
             | c | |\n\
             | d | e |\n\n\
             <table><thead><tr><th>HtmlHeaderLeft</th><th>HtmlHeaderRight</th></tr></thead>\
             <tbody><tr><td>HtmlFirst</td></tr><tr><td>HtmlSecond</td><td>HtmlValue</td></tr></tbody></table>\n\n\
             > [!NOTE]\n> note\n\n\
             > [!TIP]\n> tip\n\n\
             > [!IMPORTANT]\n> important\n\n\
             > [!WARNING]\n> warning\n\n\
             > [!CAUTION]\n> caution\n\n\
             ```\n{long_code_line}\n```"
        );

        let (multi_workspace, _editor) = open_markdown_file(cx, "test.md", &contents).await;
        cx.update(|cx| cx.set_reduce_motion(true));

        let preview_theme = cx.update(|cx| {
            let editor_theme = cx.theme().as_ref().clone();
            let editor_bg = editor_theme.colors().editor_background;

            let mut preview_theme = editor_theme;
            preview_theme.id = "preview-test-theme".into();
            preview_theme.name = "PreviewTestTheme".into();
            preview_theme.appearance = theme::Appearance::Light;
            preview_theme.styles.colors = theme::ThemeColors {
                editor_background: gpui::white(),
                border: gpui::blue(),
                border_variant: gpui::hsla(0.6, 0.8, 0.4, 1.0),
                title_bar_background: gpui::red(),
                panel_background: gpui::green(),
                ghost_element_background: gpui::hsla(0.8, 0.7, 0.95, 1.0),
                ghost_element_hover: gpui::hsla(0.8, 0.7, 0.85, 1.0),
                ghost_element_active: gpui::hsla(0.8, 0.7, 0.75, 1.0),
                scrollbar_thumb_background: gpui::hsla(0.11, 1.0, 0.5, 1.0),
                scrollbar_thumb_hover_background: gpui::hsla(0.44, 1.0, 0.5, 1.0),
                scrollbar_thumb_active_background: gpui::hsla(0.77, 1.0, 0.5, 1.0),
                text_muted: gpui::yellow(),
                ..theme::ThemeColors::light()
            };
            preview_theme.styles.status.info = gpui::hsla(0.55, 0.9, 0.5, 1.0);
            preview_theme.styles.status.success = gpui::hsla(0.35, 0.9, 0.4, 1.0);
            preview_theme.styles.status.warning = gpui::hsla(0.12, 0.9, 0.5, 1.0);
            preview_theme.styles.status.error = gpui::hsla(0.95, 0.9, 0.5, 1.0);

            assert_ne!(editor_bg, preview_theme.colors().editor_background);
            ThemeRegistry::global(cx).insert_themes([preview_theme.clone()]);
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.markdown_preview.get_or_insert_default().theme =
                        Some(settings::ThemeSelection::Static(settings::ThemeName(
                            "PreviewTestTheme".into(),
                        )));
                });
            });
            preview_theme
        });

        let _preview = open_preview_for_active_editor(cx, &multi_workspace);
        cx.run_until_parked();

        let code_block_start = contents.find("```").expect("code block start");
        let code_block_selector: &'static str =
            format!("markdown_code_block_{code_block_start}").leak();
        let button_selector: &'static str =
            format!("markdown_code_block_buttons_{}", contents.len()).leak();

        fn bounds_for(
            cx: &mut VisualTestContext,
            selector: &'static str,
        ) -> gpui::Bounds<gpui::Pixels> {
            cx.debug_bounds(selector)
                .unwrap_or_else(|| panic!("missing element: {selector}"))
        }
        let visual_cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let code_block_center = bounds_for(visual_cx, code_block_selector).center();
        visual_cx.simulate_mouse_move(point(px(0.), px(0.)), None, Modifiers::default());
        visual_cx.simulate_mouse_move(code_block_center, None, Modifiers::default());
        visual_cx.run_until_parked();

        let button_bounds = bounds_for(visual_cx, button_selector);
        let preview_colors = preview_theme.colors();
        let assert_button_background = |cx: &mut VisualTestContext, expected| {
            cx.update(|window, _| {
                let bounds = button_bounds.scale(window.scale_factor());
                let mut backgrounds = window
                    .painted_quads()
                    .into_iter()
                    .filter(|quad| quad.bounds == bounds && !quad.background.is_transparent())
                    .map(|quad| quad.background)
                    .collect::<Vec<_>>();
                backgrounds.dedup();
                assert_eq!(
                    backgrounds,
                    [
                        Background::from(preview_colors.editor_background),
                        Background::from(expected)
                    ]
                );
            });
        };
        assert_button_background(visual_cx, preview_colors.ghost_element_background);
        visual_cx.simulate_mouse_move(button_bounds.center(), None, Modifiers::default());
        visual_cx.run_until_parked();
        assert_button_background(visual_cx, preview_colors.ghost_element_hover);

        let code_block_bounds = bounds_for(visual_cx, code_block_selector);
        let md_table_bounds = bounds_for(visual_cx, "markdown_table");
        let md_header = bounds_for(visual_cx, "markdown_table_header_cell_0");
        let md_row1 = bounds_for(visual_cx, "markdown_table_cell_0_0");
        let md_row2 = bounds_for(visual_cx, "markdown_table_cell_1_0");
        let html_table_bounds = bounds_for(visual_cx, "html_table");
        let html_header = bounds_for(visual_cx, "html_table_header_cell_0");
        let html_row1 = bounds_for(visual_cx, "html_table_cell_1_0");
        let html_row1_missing = bounds_for(visual_cx, "html_table_cell_1_1");
        let html_row2 = bounds_for(visual_cx, "html_table_cell_2_0");
        let metadata_table_bounds = bounds_for(visual_cx, "markdown_metadata_block");
        let metadata_key = bounds_for(visual_cx, "markdown_metadata_cell_0_key");
        let metadata_value = bounds_for(visual_cx, "markdown_metadata_cell_0_value");

        let preview_status = preview_theme.status();

        visual_cx.simulate_mouse_move(code_block_center, None, Modifiers::default());
        visual_cx.simulate_event(gpui::ScrollEvent {
            position: code_block_center,
            delta: gpui::ScrollDelta::Pixels(point(px(-100.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        let thumb_bounds = visual_cx.update(|window, _| {
            let scale_factor = window.scale_factor();
            let quads = window.painted_quads();
            let preview_bg = Background::from(preview_colors.editor_background);
            let header_bg = Background::from(preview_colors.title_bar_background);
            let metadata_bg = Background::from(preview_colors.panel_background);

            // One cell per distinct paint path (keeping the missing HTML cell branch).
            for (bounds, expected) in [
                (md_header, header_bg),
                (md_row1, preview_bg),
                (md_row2, preview_bg),
                (html_header, header_bg),
                (html_row1, preview_bg),
                (html_row1_missing, preview_bg),
                (html_row2, preview_bg),
                (metadata_key, metadata_bg),
                (metadata_value, preview_bg),
            ] {
                let position = bounds.center().scale(scale_factor);
                let visible_bg = quads
                    .iter()
                    .filter(|quad| {
                        quad.bounds.contains(&position)
                            && quad.content_mask.bounds.contains(&position)
                            && !quad.background.is_transparent()
                    })
                    .map(|quad| quad.background)
                    .next_back();
                assert_eq!(visible_bg, Some(expected), "bounds={bounds:?}");
            }

            // Identify each outer table border quad by its exact bounds.
            for table_bounds in [md_table_bounds, html_table_bounds, metadata_table_bounds] {
                let scaled_table = table_bounds.scale(scale_factor);
                let mut border_colors = quads
                    .iter()
                    .filter(|quad| {
                        quad.bounds == scaled_table && !quad.border_color.is_transparent()
                    })
                    .map(|quad| quad.border_color)
                    .collect::<Vec<_>>();
                border_colors.dedup();
                assert_eq!(border_colors, vec![preview_colors.border]);
            }

            // Alert blockquotes use the preview theme's status colors.
            let alert_border_colors = quads
                .iter()
                .filter(|quad| {
                    !quad.border_color.is_transparent()
                        && quad.bounds.intersect(&quad.content_mask.bounds).size.width
                            == px(4.).scale(scale_factor)
                })
                .map(|quad| quad.border_color)
                .collect::<Vec<_>>();
            assert_eq!(
                alert_border_colors,
                vec![
                    preview_status.info,
                    preview_status.success,
                    preview_status.info,
                    preview_status.warning,
                    preview_status.error,
                ],
            );

            let scaled_code_block = code_block_bounds.scale(scale_factor);
            let thumb = quads
                .iter()
                .find(|quad| {
                    quad.bounds.is_contained_within(&scaled_code_block)
                        && quad.background
                            == Background::from(preview_colors.scrollbar_thumb_background)
                })
                .expect("the overflowing code block should paint the preview theme's idle thumb");
            let tracks = quads
                .iter()
                .filter(|quad| {
                    let mask = quad.content_mask.bounds;
                    quad.bounds.is_contained_within(&scaled_code_block)
                        && mask.contains(&thumb.bounds.center())
                        && mask.size.width > thumb.bounds.size.width
                        && mask.size.height < scaled_code_block.size.height
                        && !quad.background.is_transparent()
                })
                .collect::<Vec<_>>();
            let [track] = tracks.as_slice() else {
                panic!(
                    "expected one horizontal scrollbar track, got {}",
                    tracks.len()
                )
            };
            assert_eq!(track.background, preview_bg);
            thumb
                .bounds
                .map(|coordinate| px(coordinate.as_f32() / scale_factor))
        });
        let assert_thumb_interaction =
            |cx: &mut VisualTestContext, thumb_bounds: gpui::Bounds<gpui::Pixels>| {
                let assert_thumb = |cx: &mut VisualTestContext, expected| {
                    cx.update(|window, _| {
                        let colors = window
                            .painted_quads()
                            .into_iter()
                            .filter(|quad| {
                                quad.bounds == thumb_bounds.scale(window.scale_factor())
                                    && quad.content_mask.bounds.contains(&quad.bounds.center())
                            })
                            .map(|quad| quad.background)
                            .collect::<Vec<_>>();
                        assert_eq!(colors, [Background::from(expected)]);
                    })
                };
                let thumb_center = thumb_bounds.center();
                cx.simulate_mouse_move(thumb_center, None, Modifiers::default());
                assert_thumb(cx, preview_colors.scrollbar_thumb_hover_background);
                cx.simulate_mouse_down(thumb_center, MouseButton::Left, Modifiers::default());
                assert_thumb(cx, preview_colors.scrollbar_thumb_active_background);
                cx.simulate_mouse_up(thumb_center, MouseButton::Left, Modifiers::default());
                assert_thumb(cx, preview_colors.scrollbar_thumb_hover_background);
            };
        assert_thumb_interaction(visual_cx, thumb_bounds);

        let md_table_center = md_table_bounds.center();
        visual_cx.simulate_mouse_move(md_table_center, None, Modifiers::default());
        visual_cx.simulate_event(gpui::ScrollEvent {
            position: md_table_center,
            delta: gpui::ScrollDelta::Pixels(point(px(-100.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        let table_thumb_bounds = visual_cx.update(|window, _| {
            let scale_factor = window.scale_factor();
            let scaled_table = md_table_bounds.scale(scale_factor);
            let thumbs = window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.bounds.is_contained_within(&scaled_table)
                        && quad.content_mask.bounds.contains(&quad.bounds.center())
                        && quad.background
                            == Background::from(preview_colors.scrollbar_thumb_background)
                })
                .collect::<Vec<_>>();
            let [thumb] = thumbs.as_slice() else {
                panic!(
                    "expected the overflowing table to paint one preview-theme idle thumb, got {}",
                    thumbs.len()
                )
            };
            thumb
                .bounds
                .map(|coordinate| px(coordinate.as_f32() / scale_factor))
        });
        assert_thumb_interaction(visual_cx, table_thumb_bounds);
    }

    #[gpui::test]
    async fn writing_preserves_rendered_blocks_and_limits_edits_to_content(
        cx: &mut TestAppContext,
    ) {
        let original = "```mermaid\nflowchart LR\nA-->B\n```\n\n$$a+b$$\n\n![img](test.png)\n\n> [!NOTE]\n> 内容\n\n```rust\nlet x = 1;\n```\n";
        let (window, source) = open_markdown_file(cx, "rich.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.toggle_writing_mode(window, cx);
                    for target in ["flowchart", "a+b", "img"] {
                        view.edit_block(original.find(target).unwrap(), &parsed, window, cx);
                        assert!(
                            view.writing.editor.is_none(),
                            "unexpected source for {target}"
                        );
                    }
                    view.edit_block(original.find("内容").unwrap(), &parsed, window, cx);
                    let editor = view.writing.editor.as_ref().unwrap().clone();
                    assert_eq!(editor.read(cx).text(cx), "内容");
                    editor.update(cx, |editor, cx| editor.insert("新", window, cx));
                    view.edit_block(original.find("let x").unwrap(), &parsed, window, cx);
                    assert_eq!(editor.read(cx).text(cx), "let x = 1;");
                    editor.update(cx, |editor, cx| editor.insert("pub ", window, cx));
                    assert_eq!(
                        source.read(cx).text(cx),
                        original
                            .replace("内容", "新内容")
                            .replace("let x", "pub let x")
                    );
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_code_card_accepts_edits_in_an_empty_fence(cx: &mut TestAppContext) {
        let original = "```rust\n```\n";
        let (window, source) = open_markdown_file(cx, "empty-code.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    view.toggle_writing_mode(window, cx);
                    let editor = view.writing.editor.as_ref().unwrap().clone();
                    assert_eq!(editor.read(cx).text(cx), "");
                    editor.update(cx, |editor, cx| editor.insert("fn main() {}", window, cx));
                    assert_eq!(source.read(cx).text(cx), "```rust\nfn main() {}\n```\n");
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_code_card_keeps_typing_on_the_first_line(cx: &mut TestAppContext) {
        let (window, source) = open_markdown_file(cx, "empty-fence.md", "```rust\n```\n").await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| view.toggle_writing_mode(window, cx));
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.simulate_keystrokes("a b");
        visual.run_until_parked();
        assert_eq!(
            source.read_with(visual, |editor, cx| editor.text(cx)),
            "```rust\nab\n```\n"
        );
    }

    #[gpui::test]
    async fn writing_mermaid_edit_requires_an_explicit_source_selection(cx: &mut TestAppContext) {
        let original = "```mermaid\nflowchart LR\nA --> B\n```\n";
        let (window, source) = open_markdown_file(cx, "mermaid.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| view.toggle_writing_mode(window, cx));
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let source_button = visual
            .debug_bounds("mermaid-source-0")
            .expect("source button");
        let body = gpui::point(source_button.left(), source_button.bottom() + px(16.));
        visual.simulate_click(body, Modifiers::default());
        visual.run_until_parked();
        assert!(preview.read_with(visual, |view, _| view.writing.editor.is_none()));
        visual.simulate_click(source_button.center(), Modifiers::default());
        visual.run_until_parked();
        let tab = visual
            .debug_bounds("mermaid-diagram-0")
            .expect("diagram button");
        visual.simulate_click(
            gpui::point(tab.left() + px(4.), tab.bottom() + px(18.)),
            Modifiers::default(),
        );
        visual.run_until_parked();
        let code = preview.read_with(visual, |view, cx| {
            view.writing
                .editor
                .as_ref()
                .map(|editor| editor.read(cx).text(cx))
        });
        assert_eq!(code.as_deref(), Some("flowchart LR\nA --> B"));
        visual.simulate_click(tab.center(), Modifiers::default());
        visual.run_until_parked();
        assert!(preview.read_with(visual, |view, cx| {
            !view.markdown.read(cx).code_body_visible(0)
        }));
        assert_eq!(
            source.read_with(visual, |editor, cx| editor.text(cx)),
            original
        );
    }

    #[gpui::test]
    async fn writing_quote_continuation_preserves_the_alert(cx: &mut TestAppContext) {
        let original = "> [!NOTE]\n> One\n";
        let (window, source) = open_markdown_file(cx, "alert.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.writing.enabled = true;
                    view.edit_block(original.len() - 1, &parsed, window, cx);
                    let editor = view.writing.editor.as_ref().unwrap();
                    editor.update(cx, |editor, cx| editor.insert("\nTwo", window, cx));
                });
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        visual.executor().advance_clock(Duration::from_millis(500));
        visual.run_until_parked();
        assert_eq!(
            source.read_with(visual, |editor, cx| editor.text(cx)),
            "> [!NOTE]\n> One\n> Two\n"
        );
        assert!(visual.debug_bounds("writing-quote-paragraph").is_some());
        assert!(visual.debug_bounds("markdown-block-quote").is_some());
    }

    #[gpui::test]
    async fn code_language_picker_keeps_header_size_and_commits_one_edit(cx: &mut TestAppContext) {
        let original = "~~~rust ignore\nfn main() {}\n~~~\n";
        let (window, source) = open_markdown_file(cx, "languages.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    view.writing.enabled = true;
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                });
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let open = |visual: &mut VisualTestContext| {
            let header = visual
                .debug_bounds("markdown-code-language-0")
                .expect("language label");
            visual.simulate_click(
                gpui::point(header.left() + px(14.), header.center().y),
                Modifiers::default(),
            );
            visual.run_until_parked();
            let input = visual
                .debug_bounds("markdown-language-input")
                .expect("compact input");
            assert!(input.size.height <= header.size.height);
            assert_eq!(
                header,
                visual
                    .debug_bounds("markdown-code-language-0")
                    .expect("same header")
            );
        };
        open(visual);
        visual.simulate_input("j");
        visual.run_until_parked();
        visual.simulate_input("a");
        visual.run_until_parked();
        assert_eq!(source.read_with(visual, |s, cx| s.text(cx)), original);
        assert!(
            visual
                .debug_bounds("markdown-language-option-json")
                .is_none()
        );
        let java = visual
            .debug_bounds("markdown-language-option-java")
            .expect("java");
        let js = visual
            .debug_bounds("markdown-language-option-javascript")
            .expect("javascript");
        assert!(js.top() > java.top());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert_eq!(source.read_with(visual, |s, cx| s.text(cx)), original);
        assert!(visual.debug_bounds("markdown-language-input").is_none());
        open(visual);
        visual.simulate_input("ja");
        visual.simulate_keystrokes("down enter");
        visual.run_until_parked();
        assert_eq!(
            source.read_with(visual, |s, cx| s.text(cx)),
            original.replace("rust", "javascript")
        );
        visual.update(|window, cx| {
            source.update(cx, |s, cx| s.undo(&Default::default(), window, cx))
        });
        assert_eq!(source.read_with(visual, |s, cx| s.text(cx)), original);
    }

    #[gpui::test]
    async fn code_language_picker_clicks_on_an_unlabelled_fence(cx: &mut TestAppContext) {
        let original = "```\nhello\n```\n";
        let (window, source) = open_markdown_file(cx, "plain.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    view.writing.enabled = true;
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                });
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let header = visual
            .debug_bounds("markdown-code-language-0")
            .expect("empty language");
        visual.simulate_click(
            gpui::point(header.left() + px(14.), header.center().y),
            Modifiers::default(),
        );
        visual.run_until_parked();
        visual.simulate_input("py");
        visual.run_until_parked();
        let python = visual
            .debug_bounds("markdown-language-option-python")
            .expect("python");
        visual.simulate_mouse_move(python.center(), None, Modifiers::default());
        visual.simulate_click(python.center(), Modifiers::default());
        visual.run_until_parked();
        assert_eq!(
            source.read_with(visual, |s, cx| s.text(cx)),
            "```python\nhello\n```\n"
        );
    }

    #[gpui::test]
    async fn writing_click_preserves_the_code_card_and_quote_header(cx: &mut TestAppContext) {
        let original = "```rust\nlet a = 1;\n```\n\n> [!NOTE]\n> 说明\n";
        let (window, source) = open_markdown_file(cx, "cards.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    view.writing.enabled = true;
                    window.focus(&view.focus_handle, cx);
                    cx.notify();
                });
            })
            .unwrap();
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        let code = visual
            .debug_bounds("markdown_code_block_0")
            .expect("code card");
        visual.simulate_click(
            gpui::point(code.left() + px(20.), code.bottom() - px(16.)),
            Modifiers::default(),
        );
        visual.run_until_parked();
        assert!(visual.debug_bounds("writing-code-body").is_some());
        assert!(visual.debug_bounds("markdown-code-language-0").is_some());
        assert!(
            visual
                .debug_bounds("markdown-code-source-toggle-0")
                .is_none()
        );
        let quote = visual.debug_bounds("markdown-block-quote").expect("quote");
        visual.simulate_click(
            gpui::point(quote.left() + px(18.), quote.bottom() - px(10.)),
            Modifiers::default(),
        );
        visual.run_until_parked();
        assert!(visual.debug_bounds("writing-quote-paragraph").is_some());
        assert!(visual.debug_bounds("markdown-block-quote").is_some());
        assert_eq!(
            source.read_with(visual, |editor, cx| editor.text(cx)),
            original
        );
    }

    #[gpui::test]
    async fn writing_edits_shared_buffer_and_undo_survives_a_block_switch(cx: &mut TestAppContext) {
        let original = "# Title\n\nA **word**.\n\n尾部\n";
        let (window, source) = open_markdown_file(cx, "writing.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    let parsed = preview.markdown.read(cx).parsed_markdown_snapshot();
                    preview.writing.enabled = true;
                    let offset = original.find("word").unwrap();
                    preview.edit_block(offset, &parsed, window, cx);
                    let block = preview.writing.editor.as_ref().unwrap().clone();
                    assert_eq!(block.read(cx).text(cx), "A **word**.");
                    block.update(cx, |editor, cx| editor.insert("新", window, cx));
                    assert_eq!(source.read(cx).text(cx), original.replace("word", "新word"));
                    assert!(preview.is_dirty(cx));
                    // The displayed parse still precedes the insertion, so switching targets
                    // must map the old CJK offset into the current buffer.
                    preview.edit_block(original.find("尾部").unwrap(), &parsed, window, cx);
                    assert_eq!(block.read(cx).text(cx), "尾部");
                    block.update(cx, |editor, cx| {
                        editor.undo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), original);
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_respects_read_only_and_can_start_an_empty_document(cx: &mut TestAppContext) {
        let (window, source) = open_markdown_file(cx, "empty.md", "").await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    let parsed = preview.markdown.read(cx).parsed_markdown_snapshot();
                    source.update(cx, |source, _| source.set_read_only(true));
                    preview.toggle_writing_mode(window, cx);
                    assert!(!preview.writing.enabled);
                    assert!(preview.writing.editor.is_none());
                    source.update(cx, |source, _| source.set_read_only(false));
                    preview.toggle_writing_mode(window, cx);
                    preview.edit_block(0, &parsed, window, cx);
                    let block = preview.writing.editor.as_ref().unwrap();
                    block.update(cx, |editor, cx| editor.insert("# 中文\n\n正文", window, cx));
                    assert_eq!(source.read(cx).text(cx), "# 中文\n\n正文");
                    source.update(cx, |source, _| source.set_read_only(true));
                    preview.enforce_read_only(window, cx);
                    assert!(!preview.writing.enabled);
                    assert!(
                        preview
                            .writing
                            .editor
                            .as_ref()
                            .unwrap()
                            .read(cx)
                            .read_only(cx)
                    );
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_ime_keyboard_navigation_and_save(cx: &mut TestAppContext) {
        let original = "Top\n\nA **strong** line.\n";
        let (window, source) = open_markdown_file(cx, "keys.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    preview.toggle_writing_mode(window, cx);
                    let parsed = preview.markdown.read(cx).parsed_markdown_snapshot();
                    preview.edit_block(3, &parsed, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(editor::actions::MoveRight), cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                let editor = preview.read(cx).writing.editor.as_ref().unwrap().clone();
                assert_eq!(editor.read(cx).text(cx), "A **strong** line.");
                editor.update(cx, |editor, cx| {
                    let display = editor.display_snapshot(cx);
                    assert_eq!(
                        display
                            .folds_in_range(
                                editor::MultiBufferOffset(0)..display.buffer_snapshot().len()
                            )
                            .count(),
                        2
                    );
                    gpui::EntityInputHandler::replace_and_mark_text_in_range(
                        editor,
                        None,
                        "zhong",
                        Some(5..5),
                        window,
                        cx,
                    );
                    gpui::EntityInputHandler::replace_text_in_range(editor, None, "中", window, cx);
                    editor.newline(&Default::default(), window, cx);
                });
            })
            .unwrap();
        let save = window
            .update(cx, |multi, window, cx| {
                multi.workspace().update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        save.await.unwrap();
        let fs = source.read_with(cx, |source, cx| {
            source.project().unwrap().read(cx).fs().clone()
        });
        assert_eq!(
            fs.load(path!("/dir/keys.md").as_ref()).await.unwrap(),
            "Top\n\n中\nA **strong** line.\n"
        );
        assert!(!preview.read_with(cx, |preview, cx| preview.is_dirty(cx)));
    }

    #[gpui::test]
    async fn writing_cell_edits_keep_grid_and_share_history(cx: &mut TestAppContext) {
        let original = "| A | B |\n| - | - |\n| 一 | 二 |\n";
        let (window, source) = open_markdown_file(cx, "grid.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    let parsed = preview.markdown.read(cx).parsed_markdown_snapshot();
                    preview.writing.enabled = true;
                    let offset = original.find('一').unwrap();
                    preview.edit_block(offset, &parsed, window, cx);
                    let cell = preview.writing.editor.as_ref().unwrap().clone();
                    assert_eq!(cell.read(cx).text(cx), "一");
                    cell.update(cx, |editor, cx| editor.insert("x|y\nz", window, cx));
                    assert_eq!(
                        source.read(cx).text(cx),
                        original.replace("一", "x\\|y<br>z一")
                    );
                    preview.next_cell(true, window, cx);
                    assert_eq!(cell.read(cx).text(cx), "二");
                    preview.next_cell(false, window, cx);
                    assert_eq!(cell.read(cx).text(cx), "x\\|y<br>z一");
                    cell.update(cx, |editor, cx| {
                        editor.undo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), original);
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_source_mode_preserves_the_document(cx: &mut TestAppContext) {
        let (window, original) = open_markdown_file(cx, "modes.md", "# Heading\n\n正文").await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |preview, cx| {
                    preview.set_document_mode(MarkdownOpenMode::Source, window, cx);
                    let source = preview.writing.source.as_ref().unwrap().clone();
                    assert_eq!(source.read(cx).buffer(), original.read(cx).buffer());
                    source.update(cx, |editor, cx| editor.insert("前言\n\n", window, cx));
                    preview.set_document_mode(MarkdownOpenMode::Preview, window, cx);
                    assert!(preview.writing.source.is_none());
                    assert!(!preview.writing.enabled);
                    assert!(preview.is_dirty(cx));
                    preview.set_document_mode(MarkdownOpenMode::Source, window, cx);
                    assert_eq!(
                        preview.writing.source.as_ref().unwrap().read(cx).text(cx),
                        "前言\n\n# Heading\n\n正文"
                    );
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_undo_uses_one_document_history_in_every_mode(cx: &mut TestAppContext) {
        let original = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (window, source) = open_markdown_file(cx, "history.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    let last = editor::MultiBufferOffset(original.len());
                    source.update(cx, |editor, cx| editor.edit([(last..last, "tail")], cx));
                    view.writing.enabled = true;
                    view.edit_block(original.find("one").unwrap(), &parsed, window, cx);
                    let cell = view.writing.editor.as_ref().unwrap().clone();
                    cell.update(cx, |editor, cx| {
                        editor.undo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), original);
                    cell.update(cx, |editor, cx| {
                        editor.redo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), format!("{original}tail"));
                    cell.update(cx, |editor, cx| {
                        editor.finalize_last_transaction(cx);
                        editor.insert("cell-", window, cx);
                    });
                    let with_cell = original.replace("one", "cell-one");
                    let after_table = editor::MultiBufferOffset(with_cell.len());
                    source.update(cx, |editor, cx| {
                        editor.finalize_last_transaction(cx);
                        editor.edit([(after_table..after_table, "| 3 | 4 |\n")], cx);
                        editor.finalize_last_transaction(cx);
                    });
                    cell.update(cx, |editor, cx| {
                        editor.undo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), format!("{with_cell}tail"));
                    cell.update(cx, |editor, cx| {
                        editor.undo(&Default::default(), window, cx)
                    });
                    assert_eq!(source.read(cx).text(cx), format!("{original}tail"));
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn writing_cell_sequential_escapes_and_ime_offsets(cx: &mut TestAppContext) {
        let original = "| X | Y |\n| --- | --- |\n| a |b|\n";
        let (window, source) = open_markdown_file(cx, "escape.md", original).await;
        let preview = open_preview_for_active_editor(cx, &window);
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                preview.update(cx, |view, cx| {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.writing.enabled = true;
                    view.edit_block(original.find(" a ").unwrap() + 2, &parsed, window, cx);
                    let cell = view.writing.editor.as_ref().unwrap().clone();
                    cell.update(cx, |editor, cx| {
                        editor.set_use_autoclose(false);
                        for text in ["\\", "*", "word", "\\", "*"] {
                            editor.handle_input(text, window, cx);
                        }
                    });
                    assert!(source.read(cx).text(cx).ends_with("| a\\*word\\* |b|\n"));
                    view.edit_block(original.find("b|").unwrap() + 1, &parsed, window, cx);
                    cell.update(cx, |editor, cx| {
                        for text in ["\\", "*"] {
                            editor.handle_input(text, window, cx);
                        }
                        assert_eq!(editor.text(cx), "b\\* ");
                        gpui::EntityInputHandler::replace_and_mark_text_in_range(
                            editor,
                            None,
                            "🙂|z",
                            Some(3..3),
                            window,
                            cx,
                        );
                        let selected = gpui::EntityInputHandler::selected_text_range(
                            editor, false, window, cx,
                        )
                        .unwrap()
                        .range;
                        assert_eq!(selected, 7..7);
                        gpui::EntityInputHandler::replace_and_mark_text_in_range(
                            editor,
                            Some(3..4),
                            "中",
                            Some(1..1),
                            window,
                            cx,
                        );
                        assert_eq!(editor.text(cx), "b\\*🙂\\|中 ");
                        gpui::EntityInputHandler::replace_text_in_range(
                            editor, None, "", window, cx,
                        );
                        assert_eq!(editor.text(cx), "b\\*🙂\\| ");
                    });
                    assert!(source.read(cx).text(cx).ends_with("|b\\*🙂\\| |\n"));
                });
            })
            .unwrap();
    }

    async fn open_markdown_file(
        cx: &mut TestAppContext,
        file_name: &str,
        contents: &str,
    ) -> (WindowHandle<MultiWorkspace>, Entity<Editor>) {
        let app_state = init_test(cx);
        let mut entries = serde_json::Map::new();
        entries.insert(file_name.to_string(), json!(contents));
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/dir"), serde_json::Value::Object(entries))
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir")).join(file_name)],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let editor = multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item_as::<Editor>(cx)
                    .unwrap()
            })
            .unwrap();
        (multi_workspace, editor)
    }

    fn open_preview_for_active_editor(
        cx: &mut TestAppContext,
        multi_workspace: &WindowHandle<MultiWorkspace>,
    ) -> Entity<MarkdownPreviewView> {
        multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let editor: Entity<Editor> = workspace.active_item_as(cx).unwrap();
                    let preview =
                        MarkdownPreviewView::create_markdown_view(workspace, editor, window, cx);
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(preview.clone()), true, true, None, window, cx)
                    });
                    preview
                })
            })
            .unwrap()
    }

    fn dispatch_close_and_return_to_editor(
        cx: &mut TestAppContext,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        preview: &Entity<MarkdownPreviewView>,
    ) {
        multi_workspace
            .update(cx, |_, window, cx| {
                assert!(
                    preview.read(cx).focus_handle.contains_focused(window, cx),
                    "preview must be focused for the keyboard action to dispatch to it"
                );
                window.dispatch_action(Box::new(CloseAndReturnToEditor), cx);
            })
            .unwrap();
    }

    fn assert_editor_is_active_and_focused(
        cx: &mut TestAppContext,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        expected_editor: &Entity<Editor>,
    ) {
        multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let active_editor = workspace.active_item_as::<Editor>(cx).unwrap();
                assert_eq!(active_editor, *expected_editor);
                assert!(
                    expected_editor
                        .read(cx)
                        .focus_handle(cx)
                        .contains_focused(window, cx),
                    "source editor should be focused"
                );
            })
            .unwrap();
    }

    fn assert_no_markdown_preview_items(
        cx: &mut TestAppContext,
        multi_workspace: &WindowHandle<MultiWorkspace>,
    ) {
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                assert_eq!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .items_of_type::<MarkdownPreviewView>(cx)
                        .count(),
                    0
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn opens_markdown_files_in_preview_when_enabled(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "automatic.md": "# Automatic\n",
                "plain.txt": "Plain text\n",
                "targeted.md": "# Targeted\n",
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));

        let automatic_editor =
            open_project_file(cx, &project, &multi_workspace, "automatic.md", None, true).await;
        cx.update(|cx| {
            assert_editor_replaced_by_preview(workspace.read(cx), automatic_editor.as_ref(), cx);
        });

        open_project_file(cx, &project, &multi_workspace, "plain.txt", None, true).await;
        cx.update(|cx| {
            assert!(workspace.read(cx).active_item_as::<Editor>(cx).is_some());
        });

        let (target_pane, other_pane) = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let target_pane = workspace.active_pane().clone();
                    let other_pane = workspace.split_pane(
                        target_pane.clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    (target_pane, other_pane)
                })
            })
            .unwrap();
        open_project_file(
            cx,
            &project,
            &multi_workspace,
            "targeted.md",
            Some(&target_pane),
            true,
        )
        .await;
        let preview = cx.update(|cx| {
            let preview = target_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<MarkdownPreviewView>())
                .expect("the Markdown preview should open in the requested pane");
            assert_eq!(
                other_pane
                    .read(cx)
                    .items_of_type::<MarkdownPreviewView>()
                    .count(),
                0
            );
            preview
        });
        assert_eq!(
            preview_source_path(cx, &preview).as_ref(),
            rel_path("targeted.md")
        );
    }

    #[gpui::test]
    async fn first_markdown_file_opens_in_preview_before_language_load(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) =
            markdown_workspace(cx, json!({ "note.md": "# Note\n" }), true).await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));
        let editor = open_project_file(cx, &project, &multi_workspace, "note.md", None, true)
            .await
            .downcast::<Editor>()
            .unwrap();

        cx.update(|cx| {
            assert_editor_replaced_by_preview(workspace.read(cx), &editor, cx);
        });
    }

    #[gpui::test]
    async fn workspace_restore_does_not_auto_preview_markdown(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "restored.md": "# Restored\n",
                "ordinary.md": "# Ordinary\n",
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));
        workspace.update(cx, |workspace, _| workspace.set_restoring_workspace(true));

        let restored_editor =
            open_project_file(cx, &project, &multi_workspace, "restored.md", None, true)
                .await
                .downcast::<Editor>()
                .unwrap();
        cx.update(|cx| {
            let workspace = workspace.read(cx);
            assert_eq!(
                workspace.active_item_as::<Editor>(cx),
                Some(restored_editor)
            );
            assert_eq!(
                workspace.items_of_type::<MarkdownPreviewView>(cx).count(),
                0
            );
        });

        workspace.update(cx, |workspace, _| workspace.set_restoring_workspace(false));
        let ordinary_editor =
            open_project_file(cx, &project, &multi_workspace, "ordinary.md", None, true)
                .await
                .downcast::<Editor>()
                .unwrap();
        cx.update(|cx| {
            assert_editor_replaced_by_preview(workspace.read(cx), &ordinary_editor, cx);
        });
    }

    #[gpui::test]
    async fn dirty_markdown_editor_is_retained_when_auto_preview_runs(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) =
            markdown_workspace(cx, json!({ "note.md": "# Note\n" }), false).await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let editor = open_project_file(cx, &project, &multi_workspace, "note.md", None, true)
            .await
            .downcast::<Editor>()
            .unwrap();
        editor.update(cx, |editor, cx| {
            let end = editor.buffer().read(cx).snapshot(cx).len();
            editor.edit([(end..end, "dirty\n")], cx);
        });
        cx.update(|cx| set_auto_preview_enabled(cx, true));
        let (target_pane, other_pane) = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let target_pane = workspace.active_pane().clone();
                    let other_pane = workspace.split_pane(
                        target_pane.clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    (target_pane, other_pane)
                })
            })
            .unwrap();
        multi_workspace
            .update(cx, |_, window, cx| {
                workspace::move_item(
                    &target_pane,
                    &other_pane,
                    editor.entity_id(),
                    1,
                    true,
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            assert!(
                workspace
                    .panes()
                    .iter()
                    .any(|pane| pane.read(cx).index_for_item(&editor).is_some())
            );
            assert_eq!(workspace.items_of_type::<Editor>(cx).count(), 1);
            assert_eq!(
                workspace.items_of_type::<MarkdownPreviewView>(cx).count(),
                1
            );
        });
    }

    #[gpui::test]
    async fn automatic_previews_preserve_temporary_tab_semantics(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "first.md": "# First\n",
                "second.md": "# Second\n",
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));

        for path in ["first.md", "second.md"] {
            let open = multi_workspace
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.open_path_preview(
                            test_project_path(&project, path, cx),
                            None,
                            true,
                            true,
                            true,
                            window,
                            cx,
                        )
                    })
                })
                .unwrap();
            open.await.unwrap();
            cx.run_until_parked();

            let preview = cx.update(|cx| {
                let pane = workspace.read(cx).active_pane().read(cx);
                let preview = pane
                    .preview_item()
                    .and_then(|item| item.downcast::<MarkdownPreviewView>())
                    .unwrap();
                assert_eq!(pane.items_len(), 1);
                preview
            });
            assert_eq!(preview_source_path(cx, &preview).as_ref(), rel_path(path));
        }
    }

    #[gpui::test]
    async fn automatic_preview_preserves_pane_activation_and_focus(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({
                "plain.txt": "Plain\n",
                "active.md": "# Active\n",
                "background.md": "# Background\n",
            }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));
        let plain_editor =
            open_project_file(cx, &project, &multi_workspace, "plain.txt", None, true)
                .await
                .downcast::<Editor>()
                .unwrap();

        let (plain_pane, target_pane) = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let plain_pane = workspace.active_pane().clone();
                    let target_pane = workspace.split_pane(
                        plain_pane.clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    plain_editor.focus_handle(cx).focus(window, cx);
                    (plain_pane, target_pane)
                })
            })
            .unwrap();
        open_project_file(
            cx,
            &project,
            &multi_workspace,
            "active.md",
            Some(&target_pane),
            false,
        )
        .await;

        let target_preview = multi_workspace
            .update(cx, |_, window, cx| {
                assert_eq!(workspace.read(cx).active_pane(), &target_pane);
                let target_preview = target_pane
                    .read(cx)
                    .active_item()
                    .and_then(|item| item.downcast::<MarkdownPreviewView>())
                    .unwrap();
                assert!(plain_editor.focus_handle(cx).contains_focused(window, cx));
                target_preview
            })
            .unwrap();
        multi_workspace
            .update(cx, |_, window, cx| {
                target_preview.focus_handle(cx).focus(window, cx);
            })
            .unwrap();

        let open_background = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_path_preview(
                        test_project_path(&project, "background.md", cx),
                        Some(plain_pane.downgrade()),
                        false,
                        false,
                        false,
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        open_background.await.unwrap();
        cx.run_until_parked();

        multi_workspace
            .update(cx, |_, window, cx| {
                assert_eq!(workspace.read(cx).active_pane(), &target_pane);
                assert!(
                    plain_pane
                        .read(cx)
                        .active_item()
                        .and_then(|item| item.downcast::<MarkdownPreviewView>())
                        .is_some()
                );
                assert!(target_preview.focus_handle(cx).contains_focused(window, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    async fn targeted_markdown_open_reveals_the_source_position(cx: &mut TestAppContext) {
        let (_project, workspace, multi_workspace) = markdown_workspace(
            cx,
            json!({ "note.md": "# Heading\n\nFirst line\nTarget line\n" }),
            false,
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, true));
        let open_target = OpenTarget::Path(
            PathWithPosition {
                path: PathBuf::from(path!("/project/note.md")),
                row: Some(4),
                column: Some(3),
            },
            false,
            OpenTargetFoundBy::BackgroundPathResolution,
        );
        let open = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |_, cx| {
                    cx.spawn_in(window, async move |workspace, cx| {
                        open_resolved_target(&workspace, &open_target, cx).await
                    })
                })
            })
            .unwrap();
        assert!(open.await.unwrap());
        cx.run_until_parked();

        multi_workspace
            .update(cx, |_, window, cx| {
                let preview = workspace
                    .read(cx)
                    .active_item_as::<MarkdownPreviewView>(cx)
                    .unwrap();
                let editor = preview
                    .read(cx)
                    .active_editor
                    .as_ref()
                    .unwrap()
                    .editor
                    .clone();
                let source_index = editor
                    .update(cx, |editor, cx| {
                        MarkdownPreviewView::selected_source_index(editor, cx)
                    })
                    .unwrap();
                assert_eq!(preview.read(cx).active_source_index, Some(source_index));
                assert!(preview.read(cx).focus_handle.is_focused(window));
                assert!(
                    workspace
                        .read(cx)
                        .panes()
                        .iter()
                        .all(|pane| { pane.read(cx).index_for_item(&editor).is_none() })
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn preview_opens_for_the_given_pane_not_the_focused_editor(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/dir"),
                json!({
                    "a.md": "# A\n",
                    "b.md": "# B\n"
                }),
            )
            .await;

        cx.update(|cx| {
            open_paths(
                &[PathBuf::from(path!("/dir/a.md"))],
                app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let workspace = multi_workspace
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let b_buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/dir/b.md"), cx)
            })
            .await
            .unwrap();

        let (first_pane, a_editor, second_pane, b_editor) = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let first_pane = workspace.active_pane().clone();
                    let a_editor: Entity<Editor> = workspace
                        .active_item(cx)
                        .and_then(|item| item.act_as::<Editor>(cx))
                        .unwrap();
                    let project = workspace.project().clone();
                    let second_pane = workspace.split_pane(
                        first_pane.clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    let b_editor =
                        cx.new(|cx| Editor::for_buffer(b_buffer, Some(project), window, cx));
                    second_pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(b_editor.clone()), true, true, None, window, cx)
                    });
                    (first_pane, a_editor, second_pane, b_editor)
                })
            })
            .unwrap();
        cx.run_until_parked();

        // With focus in the second pane (`b.md`), simulate clicking the
        // preview button in the first pane's toolbar, which targets that
        // pane's own editor (`a.md`).
        multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    assert_eq!(
                        workspace.active_pane(),
                        &second_pane,
                        "test precondition: focus must be in the second pane"
                    );
                    MarkdownPreviewView::open_preview_in_pane(
                        workspace,
                        a_editor.clone(),
                        first_pane.clone(),
                        window,
                        cx,
                    );
                })
            })
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let preview = first_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<MarkdownPreviewView>())
                .expect("the preview must open in the pane whose button was clicked");
            let bound_editor = preview
                .read(cx)
                .active_editor
                .as_ref()
                .unwrap()
                .editor
                .clone();
            assert_eq!(
                bound_editor, a_editor,
                "the preview must be bound to the clicked pane's editor, not the focused editor"
            );
            assert_eq!(
                second_pane
                    .read(cx)
                    .active_item()
                    .and_then(|item| item.downcast::<Editor>()),
                Some(b_editor),
                "the focused pane's content must be unaffected"
            );
        });
    }

    #[gpui::test]
    async fn derives_remote_preview_source_directory(cx: &mut TestAppContext) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let worktree = project.update(cx, |project, cx| {
            project.add_test_remote_worktree("/remote/project", cx)
        });
        let file: Arc<dyn language::File> = Arc::new(project::File {
            worktree,
            path: rel_path("docs/readme.md").into(),
            disk_state: DiskState::New,
            entry_id: None,
            is_local: false,
            is_private: false,
        });
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local("# readme\n", cx);
            buffer.file_updated(file, cx);
            buffer
        });
        let (editor, cx) =
            cx.add_window_view(|window, cx| Editor::for_buffer(buffer, Some(project), window, cx));

        let folder = editor.read_with(cx, |editor, cx| {
            MarkdownPreviewView::get_folder_for_active_editor(editor, cx)
        });
        assert_eq!(folder, Some(PathBuf::from("/remote/project/docs")));
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            editor::init(cx);
            crate::init(cx);
            state
        })
    }

    async fn markdown_workspace(
        cx: &mut TestAppContext,
        files: serde_json::Value,
        lazy_language: bool,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        WindowHandle<MultiWorkspace>,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), files).await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        if lazy_language {
            register_lazy_markdown_language(&project, cx);
        } else {
            register_markdown_language(&project, cx);
        }
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        (project, workspace, multi_workspace)
    }

    async fn open_project_file(
        cx: &mut TestAppContext,
        project: &Entity<Project>,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        path: &str,
        pane: Option<&Entity<Pane>>,
        focus_item: bool,
    ) -> Box<dyn ItemHandle> {
        let open = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path(
                        test_project_path(project, path, cx),
                        pane.map(Entity::downgrade),
                        focus_item,
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        let item = open.await.unwrap();
        cx.run_until_parked();
        item
    }

    fn assert_editor_replaced_by_preview(workspace: &Workspace, editor: &dyn ItemHandle, cx: &App) {
        assert!(
            workspace
                .active_item_as::<MarkdownPreviewView>(cx)
                .is_some()
        );
        assert!(
            workspace
                .panes()
                .iter()
                .all(|pane| pane.read(cx).index_for_item(editor).is_none())
        );
    }

    fn set_auto_preview_enabled(cx: &mut App, enabled: bool) {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .markdown_preview
                    .get_or_insert_default()
                    .open_markdown_files_in_preview = Some(enabled);
            });
        });
    }

    fn test_project_path(project: &Entity<Project>, path: &str, cx: &App) -> ProjectPath {
        let worktree_id = project.read(cx).worktrees(cx).next().unwrap().read(cx).id();
        ProjectPath {
            worktree_id,
            path: rel_path(path).into(),
        }
    }

    fn markdown_language_config() -> language::LanguageConfig {
        language::LanguageConfig {
            name: "Markdown".into(),
            matcher: Arc::new(language::LanguageMatcher {
                path_suffixes: vec!["md".into(), "markdown".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn register_markdown_language(project: &Entity<Project>, cx: &mut TestAppContext) {
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(Arc::new(language::Language::new(
            markdown_language_config(),
            None,
        )));
    }

    fn register_lazy_markdown_language(project: &Entity<Project>, cx: &mut TestAppContext) {
        project
            .read_with(cx, |project, _| project.languages().clone())
            .register_test_language(markdown_language_config());
    }

    async fn wait_for_preview_serialization(cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
    }

    fn saved_preview_path(
        cx: &mut TestAppContext,
        item_id: ItemId,
        workspace_id: WorkspaceId,
    ) -> PathBuf {
        cx.update(|cx| {
            super::persistence::MarkdownPreviewDb::global(cx)
                .get_preview(item_id, workspace_id)
                .unwrap()
                .unwrap()
                .0
        })
    }

    fn preview_source_path(
        cx: &mut TestAppContext,
        preview: &Entity<MarkdownPreviewView>,
    ) -> Arc<RelPath> {
        let editor = preview.read_with(cx, |preview, _| {
            preview.active_editor.as_ref().unwrap().editor.clone()
        });
        editor_source_path(cx, &editor)
    }

    fn editor_source_path(cx: &mut TestAppContext, editor: &Entity<Editor>) -> Arc<RelPath> {
        editor.read_with(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).as_singleton().unwrap();
            buffer.read(cx).file().unwrap().path().clone()
        })
    }

    fn click_tab_menu_target(
        cx: &mut VisualTestContext,
        selector: &'static str,
        button: MouseButton,
        click_count: usize,
    ) {
        cx.run_until_parked();
        let position = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing click target: {selector}"))
            .center();
        cx.simulate_event(MouseDownEvent {
            position,
            button,
            modifiers: Modifiers::default(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position,
            button,
            modifiers: Modifiers::default(),
            click_count,
        });
    }

    fn markdown_fixture_directory(tree: &TempTree) -> PathBuf {
        tree.path().join("docs")
    }

    #[track_caller]
    fn assert_resolved_preview_image_path(
        resolved: Option<ImageSource>,
        expected_path: &std::path::Path,
    ) {
        match resolved {
            Some(ImageSource::Resource(Resource::Path(path))) => {
                assert_eq!(path.as_ref(), expected_path);
            }
            _ => panic!("Expected preview image to resolve to a local path"),
        }
    }
}
