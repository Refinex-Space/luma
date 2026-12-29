use crate::{
    DIAGNOSTICS_UPDATE_DEBOUNCE, DiagnosticStatus, ExcerptRefresh, IncludeWarnings,
    ToggleDiagnosticsRefresh, ToggleWarnings, context_range_for_entry,
    diagnostic_renderer::{DiagnosticBlock, DiagnosticRenderer},
    diagnostics_are_unchanged,
    toolbar_controls::DiagnosticsToolbarEditor,
};
use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{
    Editor, EditorEvent, ExcerptRange, MultiBuffer, PathKey,
    display_map::{BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
    multibuffer_context_lines,
};
use gpui::{
    AnyElement, App, AppContext, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Task, TaskExt, WeakEntity, Window, actions, div,
};
use language::{Buffer, Capability, DiagnosticEntry, DiagnosticEntryRef, Point};
use project::{
    DiagnosticSummary, Event, Project, ProjectItem, ProjectPath,
    project_settings::{DiagnosticSeverity, ProjectSettings},
};
use settings::Settings;
use std::{
    any::{Any, TypeId},
    cmp::{self, Ordering},
    ops::Range,
    sync::Arc,
};
use text::{Anchor, OffsetRangeExt};
use ui::{Button, ButtonStyle, Tooltip, prelude::*};
use util::ResultExt;
use workspace::{
    ItemHandle, ItemNavHistory, Workspace,
    item::{Item, ItemEvent, TabContentParams},
};

actions!(
    diagnostics,
    [
        /// Opens the project diagnostics view for the currently focused file.
        DeployCurrentFile,
    ]
);

/// The `BufferDiagnosticsEditor` is meant to be used when dealing specifically
/// with diagnostics for a single buffer, as only the excerpts of the buffer
/// where diagnostics are available are displayed.
pub(crate) struct BufferDiagnosticsEditor {
    pub project: Entity<Project>,
    focus_handle: FocusHandle,
    editor: Entity<Editor>,
    /// The current diagnostic entries in the `BufferDiagnosticsEditor`. Used to
    /// allow quick comparison of updated diagnostics, to confirm if anything
    /// has changed.
    pub(crate) diagnostics: Vec<DiagnosticEntry<Anchor>>,
    /// The blocks used to display the diagnostics' content in the editor, next
    /// to the excerpts where the diagnostic originated.
    blocks: Vec<CustomBlockId>,
    /// Multibuffer to contain all excerpts that contain diagnostics, which are
    /// to be rendered in the editor.
    multibuffer: Entity<MultiBuffer>,
    /// The buffer for which the editor is displaying diagnostics and excerpts
    /// for.
    buffer: Option<Entity<Buffer>>,
    /// The path for which the editor is displaying diagnostics for.
    project_path: ProjectPath,
    /// Summary of the number of warnings and errors for the path. Used to
    /// display the number of warnings and errors in the tab's content.
    summary: DiagnosticSummary,
    /// Whether to include warnings in the list of diagnostics shown in the
    /// editor.
    pub(crate) include_warnings: bool,
    rendered_include_warnings: bool,
    refresh: ExcerptRefresh,
    reporting_servers: HashSet<lsp::LanguageServerId>,
    /// The project's subscription, responsible for processing events related to
    /// diagnostics.
    _subscription: Subscription,
}

impl BufferDiagnosticsEditor {
    /// Creates new instance of the `BufferDiagnosticsEditor` which can then be
    /// displayed by adding it to a pane.
    pub fn new(
        project_path: ProjectPath,
        project_handle: Entity<Project>,
        buffer: Option<Entity<Buffer>>,
        include_warnings: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Subscribe to project events related to diagnostics so the
        // `BufferDiagnosticsEditor` can update its state accordingly.
        let project_event_subscription = cx.subscribe_in(
            &project_handle,
            window,
            |this, _project, event, window, cx| match event {
                Event::DiskBasedDiagnosticsStarted { .. } => {
                    cx.emit(EditorEvent::TitleChanged);
                    cx.notify();
                }
                Event::DiskBasedDiagnosticsFinished { language_server_id } => {
                    this.update_diagnostic_summary(cx);
                    if matches!(this.refresh, ExcerptRefresh::Deferred)
                        && this.uses_server(*language_server_id, cx)
                    {
                        this.update_all_excerpts(window, cx);
                    }
                }
                Event::LanguageServerRemoved(server_id) => {
                    this.update_diagnostic_summary(cx);
                    if this.reporting_servers.remove(server_id) && !this.diagnostics.is_empty() {
                        this.update_all_excerpts(window, cx);
                    }
                }
                Event::DiagnosticsUpdated { paths, .. } if paths.contains(&this.project_path) => {
                    this.update_diagnostic_summary(cx);
                    // Preserve the selection while editing an excerpt. An empty
                    // view has no selection to protect and must accept its first report.
                    if this.multibuffer.read(cx).is_empty()
                        || !this.editor.focus_handle(cx).contains_focused(window, cx)
                        || this.refresh.is_updating()
                        || this.summary.error_count == 0
                            && (!this.include_warnings || this.summary.warning_count == 0)
                    {
                        this.update_all_excerpts(window, cx);
                    } else {
                        this.refresh = ExcerptRefresh::Deferred;
                    }
                }
                _ => {}
            },
        );

        let focus_handle = cx.focus_handle();

        cx.on_focus_in(
            &focus_handle,
            window,
            |buffer_diagnostics_editor, window, cx| buffer_diagnostics_editor.focus_in(window, cx),
        )
        .detach();

        cx.on_focus_out(
            &focus_handle,
            window,
            |buffer_diagnostics_editor, _event, window, cx| {
                buffer_diagnostics_editor.focus_out(window, cx)
            },
        )
        .detach();

        let summary = project_handle
            .read(cx)
            .diagnostic_summary_for_path(&project_path, cx);

        let multibuffer = cx.new(|cx| MultiBuffer::new(project_handle.read(cx).capability()));
        let max_severity = Self::max_diagnostics_severity(include_warnings);
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_multibuffer(
                multibuffer.clone(),
                Some(project_handle.clone()),
                window,
                cx,
            );
            editor.set_vertical_scroll_margin(5, cx);
            editor.disable_inline_diagnostics();
            editor.set_max_diagnostics_severity(max_severity, cx);
            editor.set_all_diagnostics_active(cx);
            editor
        });

        // Subscribe to events triggered by the editor in order to correctly
        // update the buffer's excerpts.
        cx.subscribe_in(
            &editor,
            window,
            |buffer_diagnostics_editor, _editor, event: &EditorEvent, window, cx| {
                cx.emit(event.clone());

                match event {
                    // If the user tries to focus on the editor but there's actually
                    // no excerpts for the buffer, focus back on the
                    // `BufferDiagnosticsEditor` instance.
                    EditorEvent::Focused => {
                        if buffer_diagnostics_editor.multibuffer.read(cx).is_empty() {
                            window.focus(&buffer_diagnostics_editor.focus_handle, cx);
                        }
                    }
                    EditorEvent::Blurred
                        if matches!(
                            buffer_diagnostics_editor.refresh,
                            ExcerptRefresh::Deferred
                        ) =>
                    {
                        buffer_diagnostics_editor.update_all_excerpts(window, cx)
                    }
                    _ => {}
                }
            },
        )
        .detach();

        let diagnostics = vec![];
        let mut buffer_diagnostics_editor = Self {
            project: project_handle,
            focus_handle,
            editor,
            diagnostics,
            blocks: Default::default(),
            multibuffer,
            buffer: None,
            project_path,
            summary,
            include_warnings,
            rendered_include_warnings: include_warnings,
            refresh: ExcerptRefresh::Idle,
            reporting_servers: HashSet::default(),
            _subscription: project_event_subscription,
        };

        if let Some(buffer) = buffer {
            buffer_diagnostics_editor.attach_buffer(buffer, cx);
        }
        buffer_diagnostics_editor.update_all_excerpts(window, cx);
        buffer_diagnostics_editor
    }

    fn deploy(
        workspace: &mut Workspace,
        _: &DeployCurrentFile,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        // Determine the currently opened path by finding the active editor and
        // finding the project path for the buffer.
        // If there's no active editor with a project path, avoiding deploying
        // the buffer diagnostics view.
        if let Some(editor) = workspace.active_item_as::<Editor>(cx)
            && let Some(project_path) = editor.read(cx).active_project_path(cx)
        {
            // Check if there's already a `BufferDiagnosticsEditor` tab for this
            // same path, and if so, focus on that one instead of creating a new
            // one.
            let existing_editor = workspace
                .items_of_type::<BufferDiagnosticsEditor>(cx)
                .find(|editor| editor.read(cx).project_path == project_path);

            if let Some(editor) = existing_editor {
                workspace.activate_item(&editor, true, true, window, cx);
            } else {
                let include_warnings = match cx.try_global::<IncludeWarnings>() {
                    Some(include_warnings) => include_warnings.0,
                    None => ProjectSettings::get_global(cx).diagnostics.include_warnings,
                };

                let item = cx.new(|cx| {
                    Self::new(
                        project_path,
                        workspace.project().clone(),
                        editor.read(cx).buffer().read(cx).as_singleton(),
                        include_warnings,
                        window,
                        cx,
                    )
                });

                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            }
        }
    }

    pub fn register(
        workspace: &mut Workspace,
        _window: Option<&mut Window>,
        _: &mut Context<Workspace>,
    ) {
        workspace.register_action(Self::deploy);
    }

    fn attach_buffer(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        // A first empty report emits no project summary event. Track its
        // source only while this view and the publishing server are live.
        cx.subscribe(&buffer, |this, _, event, cx| match event {
            language::BufferEvent::Operation {
                operation: language::Operation::UpdateDiagnostics { server_id, .. },
                ..
            } if this.reporting_servers.insert(*server_id) => {
                cx.emit(EditorEvent::TitleChanged);
                cx.notify();
            }
            language::BufferEvent::Edited { .. } | language::BufferEvent::FileHandleChanged
                if !this.reporting_servers.is_empty() =>
            {
                this.reporting_servers.clear();
                cx.emit(EditorEvent::TitleChanged);
                cx.notify();
            }
            _ => {}
        })
        .detach();
        self.buffer = Some(buffer);
    }

    fn uses_server(&self, id: lsp::LanguageServerId, cx: &App) -> bool {
        self.reporting_servers.contains(&id)
            || self.buffer.as_ref().is_some_and(|buffer| {
                self.project
                    .read(cx)
                    .lsp_store()
                    .read(cx)
                    .language_server_ids_for_opened_buffer(buffer.read(cx).remote_id())
                    .is_some_and(|servers| servers.contains(&id))
            })
    }

    fn display_path(&self, cx: &App) -> String {
        let project = self.project.read(cx);
        if self.project_path.path.is_empty() {
            // A file opened as its own worktree has no relative path.
            return project
                .worktree_for_id(self.project_path.worktree_id, cx)
                .map(|tree| tree.read(cx).root_name_str().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| ui::t("Open File").to_owned());
        }
        self.project_path
            .path
            .display(project.path_style(cx))
            .to_string()
    }

    fn status(&self, cx: &App) -> DiagnosticStatus {
        let project = self.project.read(cx);
        let checking = project
            .language_servers_running_disk_based_diagnostics(cx)
            .any(|id| self.uses_server(id, cx));
        let has_report = !self.diagnostics.is_empty()
            || project
                .language_server_statuses(cx)
                .any(|(id, _)| self.reporting_servers.contains(&id));
        DiagnosticStatus::new(
            self.summary,
            self.include_warnings,
            has_report,
            checking,
            &self.refresh,
        )
    }

    fn update_diagnostic_summary(&mut self, cx: &mut Context<Self>) {
        self.summary = self
            .project
            .read(cx)
            .diagnostic_summary_for_path(&self.project_path, cx);
        cx.emit(EditorEvent::TitleChanged);
        cx.notify();
    }

    fn toggle_diagnostics_refresh(
        &mut self,
        _: &ToggleDiagnosticsRefresh,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refresh.is_updating() {
            self.refresh = ExcerptRefresh::Stopped;
            cx.emit(EditorEvent::TitleChanged);
            cx.notify();
        } else {
            self.update_diagnostic_summary(cx);
            self.update_all_excerpts(window, cx);
        }
    }

    fn update_all_excerpts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.is_none()
            && let Some(buffer) = self
                .project
                .read(cx)
                .get_open_buffer(&self.project_path, cx)
        {
            self.attach_buffer(buffer, cx);
        }
        let Some(buffer) = self.buffer.clone() else {
            self.refresh = ExcerptRefresh::Failed;
            cx.emit(EditorEvent::TitleChanged);
            cx.notify();
            return;
        };
        let task = cx.spawn_in(window, async move |editor, cx| {
            cx.background_executor()
                .timer(DIAGNOSTICS_UPDATE_DEBOUNCE)
                .await;
            let result = editor
                .update_in(cx, |editor, window, cx| {
                    editor.update_excerpts(buffer, window, cx)
                })?
                .await;
            editor.update(cx, |editor, cx| {
                editor.refresh = if result.log_err().is_some() {
                    ExcerptRefresh::Idle
                } else {
                    ExcerptRefresh::Failed
                };
                cx.emit(EditorEvent::TitleChanged);
                cx.notify();
            })?;
            Ok(())
        });
        self.refresh = ExcerptRefresh::Updating { _task: task };
        cx.emit(EditorEvent::TitleChanged);
        cx.notify();
    }

    /// Updates the excerpts in the `BufferDiagnosticsEditor` for a single
    /// buffer.
    fn update_excerpts(
        &mut self,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let was_empty = self.multibuffer.read(cx).is_empty();
        let multibuffer_context = multibuffer_context_lines(cx);
        let buffer_snapshot = buffer.read(cx).snapshot();
        let buffer_snapshot_max = buffer_snapshot.max_point();
        let max_severity = Self::max_diagnostics_severity(self.include_warnings)
            .into_lsp()
            .unwrap_or(lsp::DiagnosticSeverity::WARNING);

        cx.spawn_in(window, async move |buffer_diagnostics_editor, mut cx| {
            // Fetch the diagnostics for the whole of the buffer
            // (`Point::zero()..buffer_snapshot.max_point()`) so we can confirm
            // if the diagnostics changed, if it didn't, early return as there's
            // nothing to update.
            let diagnostics = buffer_snapshot
                .diagnostics_in_range::<_, Anchor>(Point::zero()..buffer_snapshot_max, false)
                .collect::<Vec<_>>();

            let unchanged = buffer_diagnostics_editor.read_with(cx, |editor, _| {
                editor.include_warnings == editor.rendered_include_warnings
                    && diagnostics_are_unchanged(
                        &editor.diagnostics,
                        &diagnostics,
                        &buffer_snapshot,
                    )
            })?;
            if unchanged {
                return Ok(());
            }

            let entries = diagnostics
                .iter()
                .map(DiagnosticEntryRef::to_owned)
                .collect();
            // Mapping between the Group ID and a vector of DiagnosticEntry.
            let mut grouped: HashMap<usize, Vec<_>> = HashMap::default();
            for entry in diagnostics {
                grouped
                    .entry(entry.diagnostic.group_id)
                    .or_default()
                    .push(DiagnosticEntryRef {
                        range: entry.range.to_point(&buffer_snapshot),
                        diagnostic: entry.diagnostic,
                    })
            }

            let mut blocks: Vec<DiagnosticBlock> = Vec::new();
            for (_, group) in grouped {
                // If the minimum severity of the group is higher than the
                // maximum severity, or it doesn't even have severity, skip this
                // group.
                if group
                    .iter()
                    .map(|d| d.diagnostic.severity)
                    .min()
                    .is_none_or(|severity| severity > max_severity)
                {
                    continue;
                }

                let languages = buffer_diagnostics_editor
                    .read_with(cx, |b, cx| b.project.read(cx).languages().clone())
                    .ok();

                let diagnostic_blocks = cx.update(|_window, cx| {
                    DiagnosticRenderer::diagnostic_blocks_for_group(
                        group,
                        buffer_snapshot.remote_id(),
                        Some(Arc::new(buffer_diagnostics_editor.clone())),
                        languages,
                        cx,
                    )
                })?;

                // For each of the diagnostic blocks to be displayed in the
                // editor, figure out its index in the list of blocks.
                //
                // The following rules are used to determine the order:
                // 1. Blocks with a lower start position should come first.
                // 2. If two blocks have the same start position, the one with
                // the higher end position should come first.
                for diagnostic_block in diagnostic_blocks {
                    let index = blocks.partition_point(|probe| {
                        match probe
                            .initial_range
                            .start
                            .cmp(&diagnostic_block.initial_range.start)
                        {
                            Ordering::Less => true,
                            Ordering::Greater => false,
                            Ordering::Equal => {
                                probe.initial_range.end > diagnostic_block.initial_range.end
                            }
                        }
                    });

                    blocks.insert(index, diagnostic_block);
                }
            }

            // Build the excerpt ranges for this specific buffer's diagnostics,
            // so those excerpts can later be used to update the excerpts shown
            // in the editor.
            // This is done by iterating over the list of diagnostic blocks and
            // determine what range does the diagnostic block span.
            let mut excerpt_ranges: Vec<ExcerptRange<_>> = Vec::new();

            for diagnostic_block in blocks.iter() {
                let excerpt_range = context_range_for_entry(
                    diagnostic_block.initial_range.clone(),
                    multibuffer_context,
                    buffer_snapshot.clone(),
                    &mut cx,
                )
                .await;
                let initial_range = buffer_snapshot
                    .anchor_after(diagnostic_block.initial_range.start)
                    ..buffer_snapshot.anchor_before(diagnostic_block.initial_range.end);

                let bin_search = |probe: &ExcerptRange<text::Anchor>| {
                    let context_start = || {
                        probe
                            .context
                            .start
                            .cmp(&excerpt_range.start, &buffer_snapshot)
                    };
                    let context_end =
                        || probe.context.end.cmp(&excerpt_range.end, &buffer_snapshot);
                    let primary_start = || {
                        probe
                            .primary
                            .start
                            .cmp(&initial_range.start, &buffer_snapshot)
                    };
                    let primary_end =
                        || probe.primary.end.cmp(&initial_range.end, &buffer_snapshot);
                    context_start()
                        .then_with(context_end)
                        .then_with(primary_start)
                        .then_with(primary_end)
                        .then(cmp::Ordering::Greater)
                };

                let index = excerpt_ranges
                    .binary_search_by(bin_search)
                    .unwrap_or_else(|i| i);

                excerpt_ranges.insert(
                    index,
                    ExcerptRange {
                        context: excerpt_range,
                        primary: initial_range,
                    },
                )
            }

            // Finally, update the editor's content with the new excerpt ranges
            // for this editor, as well as the diagnostic blocks.
            buffer_diagnostics_editor.update_in(cx, |buffer_diagnostics_editor, window, cx| {
                // Remove the list of `CustomBlockId` from the editor's display
                // map, ensuring that if any diagnostics have been solved, the
                // associated block stops being shown.
                let block_ids = buffer_diagnostics_editor.blocks.clone();

                buffer_diagnostics_editor.editor.update(cx, |editor, cx| {
                    editor.display_map.update(cx, |display_map, cx| {
                        display_map.remove_blocks(block_ids.into_iter().collect(), cx);
                    })
                });

                let excerpt_ranges: Vec<_> = excerpt_ranges
                    .into_iter()
                    .map(|range| ExcerptRange {
                        context: range.context.to_point(&buffer_snapshot),
                        primary: range.primary.to_point(&buffer_snapshot),
                    })
                    .collect();
                buffer_diagnostics_editor
                    .multibuffer
                    .update(cx, |multibuffer, cx| {
                        multibuffer.set_excerpt_ranges_for_path(
                            PathKey::for_buffer(&buffer, cx),
                            buffer.clone(),
                            &buffer_snapshot,
                            excerpt_ranges.clone(),
                            cx,
                        )
                    });
                let multibuffer_snapshot =
                    buffer_diagnostics_editor.multibuffer.read(cx).snapshot(cx);
                let anchor_ranges: Vec<Range<editor::Anchor>> = excerpt_ranges
                    .into_iter()
                    .filter_map(|range| {
                        let text_range = buffer_snapshot.anchor_range_inside(range.primary);
                        let start = multibuffer_snapshot.anchor_in_buffer(text_range.start)?;
                        let end = multibuffer_snapshot.anchor_in_buffer(text_range.end)?;
                        Some(start..end)
                    })
                    .collect();

                if was_empty {
                    if let Some(anchor_range) = anchor_ranges.first() {
                        let range_to_select = anchor_range.start..anchor_range.start;

                        buffer_diagnostics_editor.editor.update(cx, |editor, cx| {
                            editor.change_selections(Default::default(), window, cx, |selection| {
                                selection.select_anchor_ranges([range_to_select])
                            })
                        });

                        // If the `BufferDiagnosticsEditor` is currently
                        // focused, move focus to its editor.
                        if buffer_diagnostics_editor.focus_handle.is_focused(window) {
                            buffer_diagnostics_editor
                                .editor
                                .read(cx)
                                .focus_handle(cx)
                                .focus(window, cx);
                        }
                    }
                }

                // Cloning the blocks before moving ownership so these can later
                // be used to set the block contents for testing purposes.
                #[cfg(test)]
                let cloned_blocks = blocks.clone();

                // Build new diagnostic blocks to be added to the editor's
                // display map for the new diagnostics. Update the `blocks`
                // property before finishing, to ensure the blocks are removed
                // on the next execution.
                let editor_blocks = anchor_ranges
                    .into_iter()
                    .zip(blocks)
                    .map(|(anchor, block)| {
                        let editor = buffer_diagnostics_editor.editor.downgrade();

                        BlockProperties {
                            placement: BlockPlacement::Near(anchor.start),
                            height: Some(1),
                            style: BlockStyle::Flex,
                            render: Arc::new(move |block_context| {
                                block.render_block(editor.clone(), block_context)
                            }),
                            priority: 1,
                        }
                    });

                let block_ids = buffer_diagnostics_editor.editor.update(cx, |editor, cx| {
                    editor.display_map.update(cx, |display_map, cx| {
                        display_map.insert_blocks(editor_blocks, cx)
                    })
                });

                // In order to be able to verify which diagnostic blocks are
                // rendered in the editor, the `set_block_content_for_tests`
                // function must be used, so that the
                // `editor::test::editor_content_with_blocks` function can then
                // be called to fetch these blocks.
                #[cfg(test)]
                {
                    for (block_id, block) in block_ids.iter().zip(cloned_blocks.iter()) {
                        let markdown = block.markdown.clone();
                        editor::test::set_block_content_for_tests(
                            &buffer_diagnostics_editor.editor,
                            *block_id,
                            cx,
                            move |cx| {
                                markdown::MarkdownElement::rendered_text(
                                    markdown.clone(),
                                    cx,
                                    editor::hover_popover::diagnostics_markdown_style,
                                )
                            },
                        );
                    }
                }

                buffer_diagnostics_editor.diagnostics = entries;
                buffer_diagnostics_editor.rendered_include_warnings =
                    buffer_diagnostics_editor.include_warnings;
                buffer_diagnostics_editor.blocks = block_ids;
                if buffer_diagnostics_editor.multibuffer.read(cx).is_empty()
                    && buffer_diagnostics_editor
                        .editor
                        .focus_handle(cx)
                        .is_focused(window)
                {
                    window.focus(&buffer_diagnostics_editor.focus_handle, cx);
                }
                cx.notify()
            })
        })
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // If the `BufferDiagnosticsEditor` is focused and the multibuffer is
        // not empty, focus on the editor instead, which will allow the user to
        // start interacting and editing the buffer's contents.
        if self.focus_handle.is_focused(window) && !self.multibuffer.read(cx).is_empty() {
            self.editor.focus_handle(cx).focus(window, cx)
        }
    }

    fn focus_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.refresh, ExcerptRefresh::Deferred)
            && !self.focus_handle.is_focused(window)
            && !self.editor.focus_handle(cx).is_focused(window)
        {
            self.update_all_excerpts(window, cx);
        }
    }

    pub fn toggle_warnings(
        &mut self,
        _: &ToggleWarnings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let include_warnings = !self.include_warnings;
        let max_severity = Self::max_diagnostics_severity(include_warnings);

        self.editor.update(cx, |editor, cx| {
            editor.set_max_diagnostics_severity(max_severity, cx);
        });

        self.include_warnings = include_warnings;
        self.update_all_excerpts(window, cx);
    }

    fn max_diagnostics_severity(include_warnings: bool) -> DiagnosticSeverity {
        match include_warnings {
            true => DiagnosticSeverity::Warning,
            false => DiagnosticSeverity::Error,
        }
    }

    #[cfg(test)]
    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    #[cfg(test)]
    pub fn summary(&self) -> &DiagnosticSummary {
        &self.summary
    }
}

impl Focusable for BufferDiagnosticsEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<EditorEvent> for BufferDiagnosticsEditor {}

impl Item for BufferDiagnosticsEditor {
    type Event = EditorEvent;

    fn act_as_type<'a>(
        &'a self,
        type_id: std::any::TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else {
            None
        }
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

    fn can_save(&self, _cx: &App) -> bool {
        true
    }

    fn can_split(&self) -> bool {
        true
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
        Task::ready(Some(cx.new(|cx| {
            BufferDiagnosticsEditor::new(
                self.project_path.clone(),
                self.project.clone(),
                self.buffer.clone(),
                self.include_warnings,
                window,
                cx,
            )
        })))
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn for_each_project_item(&self, cx: &App, f: &mut dyn FnMut(EntityId, &dyn ProjectItem)) {
        self.editor.for_each_project_item(cx, f);
    }

    fn active_project_path(&self, _cx: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.multibuffer.read(cx).has_conflict(cx)
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.multibuffer.read(cx).has_deleted_file(cx)
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.multibuffer.read(cx).is_dirty(cx)
    }

    fn capability(&self, cx: &App) -> Capability {
        self.multibuffer.read(cx).capability()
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

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.reload(project, window, cx)
    }

    fn save(
        &mut self,
        options: workspace::item::SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.save(options, project, window, cx)
    }

    fn save_as(
        &mut self,
        _project: Entity<Project>,
        _path: ProjectPath,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        unreachable!()
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history));
        })
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let filename = self
            .project_path
            .path
            .file_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| self.display_path(cx));
        self.status(cx).tab(params, Some(filename.into()))
    }

    fn tab_content_text(&self, _detail: usize, _app: &App) -> SharedString {
        ui::t("Buffer Diagnostics").into()
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(self.status(cx).description(&format!(
            "{} - {}",
            ui::t("Buffer Diagnostics"),
            self.display_path(cx)
        )))
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Buffer Diagnostics Opened")
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }
}

impl Render for BufferDiagnosticsEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = (!self.multibuffer.read(cx).is_empty()).then(|| self.editor.clone());
        let file = editor.is_none().then(|| {
            Button::new("open-file", self.display_path(cx))
                .style(ButtonStyle::Transparent)
                .aria_description(ui::t("Open File"))
                .tab_index(0isize)
                .truncate(true)
                .tooltip(Tooltip::text(ui::t("Open File")))
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(workspace) = Workspace::for_window(window, cx) {
                        workspace.update(cx, |workspace, cx| {
                            workspace
                                .open_path(this.project_path.clone(), None, true, window, cx)
                                .detach_and_log_err(cx);
                        });
                    }
                }))
        });
        let child = self.status(cx).content(
            editor,
            file,
            cx.listener(|this, _, window, cx| {
                this.toggle_warnings(&ToggleWarnings, window, cx);
            }),
            cx,
        );

        div()
            .key_context("Diagnostics")
            .track_focus(&self.focus_handle(cx))
            .size_full()
            .on_action(cx.listener(Self::toggle_warnings))
            .on_action(cx.listener(Self::toggle_diagnostics_refresh))
            .child(child)
    }
}

impl DiagnosticsToolbarEditor for WeakEntity<BufferDiagnosticsEditor> {
    fn include_warnings(&self, cx: &App) -> bool {
        self.read_with(cx, |buffer_diagnostics_editor, _cx| {
            buffer_diagnostics_editor.include_warnings
        })
        .unwrap_or(false)
    }

    fn is_updating(&self, cx: &App) -> bool {
        self.read_with(cx, |editor, _| editor.refresh.is_updating())
            .unwrap_or(false)
    }

    fn toggle_refresh(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |editor, cx| {
            editor.toggle_diagnostics_refresh(&ToggleDiagnosticsRefresh, window, cx);
        })
        .log_err();
    }

    fn toggle_warnings(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |editor, cx| {
            editor.toggle_warnings(&ToggleWarnings, window, cx);
        })
        .log_err();
    }

    fn get_diagnostics_for_buffer(
        &self,
        _buffer_id: text::BufferId,
        cx: &App,
    ) -> Vec<language::DiagnosticEntry<text::Anchor>> {
        self.read_with(cx, |buffer_diagnostics_editor, _cx| {
            buffer_diagnostics_editor.diagnostics.clone()
        })
        .unwrap_or_default()
    }
}
