use super::*;
use editor::scroll::Autoscroll;
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, PopoverMenu};

pub(super) struct ChangedFile {
    pub(super) path: RepoPath,
    pub(super) status: CommitFileStatus,
    pub(super) binary: bool,
}

impl ChangedFile {
    pub(super) fn sorted(files: &mut [CommitFile]) -> Arc<[Self]> {
        // Excerpts are ordered by PathKey even when the requested file loads first.
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        files
            .iter()
            .map(|file| Self {
                path: file.path.clone(),
                status: file.status(),
                binary: file.is_binary,
            })
            .collect()
    }
}

impl CommitView {
    pub(super) fn observe_editor(editor: &Entity<SplittableEditor>, cx: &mut Context<Self>) {
        cx.subscribe(editor, |_, _, event: &EditorEvent, cx| {
            if matches!(
                event,
                EditorEvent::SelectionsChanged { .. }
                    | EditorEvent::Focused
                    | EditorEvent::BufferFoldToggled { .. }
            ) {
                cx.notify();
            }
        })
        .detach();
        cx.observe(editor, |_, _, cx| cx.notify()).detach();
    }

    pub(super) fn current_file_index(&self, cx: &App) -> Option<usize> {
        let editor = self.editor.read(cx).focused_editor().read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let (anchor, _) =
            snapshot.anchor_to_buffer_anchor(editor.selections.newest_anchor().head())?;
        // A split's left-hand buffer has no working-tree file. Both sides still
        // share the repository-relative path key.
        let key = snapshot.path_for_buffer(anchor.buffer_id)?;
        self.files
            .binary_search_by(|file| file.path.as_ref().cmp(&key.path))
            .ok()
    }

    pub(super) fn current_file(&self, cx: &App) -> Option<&ChangedFile> {
        self.files.get(self.current_file_index(cx)?)
    }

    fn toggle_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_filter.is_none() {
            self.editor
                .read(cx)
                .rhs_editor()
                .clone()
                .update(cx, |editor, cx| {
                    editor.toggle_fold_all(&editor::actions::ToggleFoldAll, window, cx);
                });
            return;
        }
        if self.load_state != DiffLoad::Ready
            || self.current_file(cx).is_none_or(|file| file.binary)
        {
            return;
        }
        let multibuffer = self.multibuffer.read(cx);
        let Some(buffer) = multibuffer.all_buffers_iter().next() else {
            return;
        };
        let id = buffer.read(cx).remote_id();
        let Some(diff) = multibuffer.diff_for(id) else {
            return;
        };
        let snapshot = multibuffer.snapshot(cx);
        let Some(path) = snapshot.path_for_buffer(id).cloned() else {
            return;
        };
        let full_file = !self.showing_full_file;
        let (ranges, context_lines) = Self::excerpt_ranges(&buffer, &diff, full_file, cx);
        self.editor.update(cx, |split, cx| {
            // Replacing excerpts changes the multibuffer coordinates. Save selections
            // as positions in the source buffer, including backwards selections.
            let point = |anchor| {
                snapshot
                    .anchor_to_buffer_anchor(anchor)
                    .map(|(anchor, buffer)| language::ToPoint::to_point(&anchor, buffer))
            };
            let selections = split
                .rhs_editor()
                .read(cx)
                .selections
                .disjoint_anchors()
                .iter()
                .filter_map(|selection| Some(point(selection.tail())?..point(selection.head())?))
                .collect::<Vec<_>>();
            split.remove_excerpts_for_path(path.clone(), cx);
            split.update_excerpts_for_path(path, buffer.clone(), ranges, context_lines, diff, cx);
            split.rhs_editor().update(cx, |editor, cx| {
                editor.set_allow_git_diff_scrollbar_markers(full_file, cx);
                let multibuffer = editor.buffer().read(cx);
                let anchor = |point| multibuffer.buffer_point_to_anchor(&buffer, point, cx);
                let selections = selections
                    .into_iter()
                    .filter_map(|range| Some(anchor(range.start)?..anchor(range.end)?))
                    .collect::<Vec<_>>();
                if !selections.is_empty() {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).nav_history(false),
                        window,
                        cx,
                        |collection| collection.select_ranges(selections),
                    );
                }
            });
        });
        self.showing_full_file = full_file;
        cx.notify();
    }

    pub(super) fn context_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let single = self.file_filter.is_some();
        let expanded = if single {
            self.showing_full_file
        } else {
            !self
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .has_any_buffer_folded(cx)
        };
        let label = match (single, expanded) {
            (true, true) => ui::t("Collapse Unchanged Fragments"),
            (true, false) => ui::t("Show Full File"),
            (false, true) => ui::t("Collapse All Files"),
            (false, false) => ui::t("Expand All Files"),
        };
        let disabled = self.load_state != DiffLoad::Ready
            || single
                && (self.current_file(cx).is_none_or(|file| file.binary)
                    || self
                        .multibuffer
                        .read(cx)
                        .snapshot(cx)
                        .diff_hunks()
                        .next()
                        .is_none());
        div()
            .debug_selector(|| "commit-toggle-context".into())
            .child(
                IconButton::new(
                    "commit-context",
                    if expanded {
                        IconName::ChevronDownUp
                    } else {
                        IconName::ChevronUpDown
                    },
                )
                .icon_size(IconSize::Small)
                .disabled(disabled)
                .aria_label(label)
                .tooltip(Tooltip::text(label))
                .on_click(cx.listener(|view, _, window, cx| view.toggle_context(window, cx))),
            )
    }

    pub(super) fn move_by_file(
        &mut self,
        offset: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self
            .current_file_index(cx)
            .and_then(|index| index.checked_add_signed(offset))
        {
            self.move_to_file(index, window, cx);
        }
    }

    fn move_to_file(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.files.get(index) else {
            return;
        };
        if let Some(current) = &self.file_filter {
            if current != &file.path && self.load_state == DiffLoad::Ready {
                self.file_filter = Some(file.path.clone());
                self.reveal_file = self.file_filter.clone();
                self.editor
                    .read(cx)
                    .rhs_editor()
                    .focus_handle(cx)
                    .focus(window, cx);
                self.load_files(Vec::new(), window, cx);
                cx.notify();
            }
            return;
        }
        let key = PathKey::with_sort_prefix(FILE_NAMESPACE_SORT_PREFIX, file.path.as_ref().clone());
        let Some(position) = self.multibuffer.read(cx).location_for_path(&key, cx) else {
            return;
        };
        let editor = self.editor.read(cx).rhs_editor().clone();
        editor.focus_handle(cx).focus(window, cx);
        editor.update(cx, |editor, cx| {
            if !file.binary
                && let Some(id) = position.buffer_id()
                && editor.is_buffer_folded(id, cx)
            {
                editor.unfold_buffer(id, cx);
            }
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::focused()),
                window,
                cx,
                |selections| selections.select_ranges([position..position]),
            );
        });
    }

    pub(super) fn source_path(&self, path: &RepoPath, cx: &App) -> Option<ProjectPath> {
        let project_path = self
            .repository
            .read(cx)
            .repo_path_to_project_path(path, cx)?;
        self.project
            .read(cx)
            .entry_for_path(&project_path, cx)?
            .is_file()
            .then_some(project_path)
    }

    pub(super) fn open_file_at_head(&self, path: &RepoPath, window: &mut Window, cx: &mut App) {
        let Some(project_path) = self.source_path(path, cx) else {
            return;
        };
        let editor = self.editor.read(cx).rhs_editor().read(cx);
        let snapshot = self.multibuffer.read(cx).snapshot(cx);
        let cursor =
            multi_buffer::ToPoint::to_point(&editor.selections.newest_anchor().head(), &snapshot);
        let row = snapshot
            .point_to_buffer_point(cursor)
            .and_then(|(buffer, point)| {
                (buffer.file()?.path() == path.as_ref()).then_some(point.row)
            });
        let workspace = self.workspace.clone();
        let task = workspace.update(cx, |workspace, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        });
        window
            .spawn(cx, async move |cx| {
                let item = task?.await?;
                if let Some(row) = row {
                    cx.update(|window, cx| {
                        if let Some(editor) = item.act_as::<Editor>(cx) {
                            editor.update(cx, |editor, cx| {
                                let end = editor.buffer().read(cx).snapshot(cx).max_point();
                                let point = language::Point::new(row.min(end.row), 0);
                                editor.change_selections(
                                    SelectionEffects::scroll(Autoscroll::center()),
                                    window,
                                    cx,
                                    |selections| selections.select_ranges([point..point]),
                                );
                            });
                        }
                    })?;
                }
                anyhow::Ok(())
            })
            .detach_and_notify_err(workspace, window, cx);
    }

    pub(super) fn render_file_navigation(
        &self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let index = self.current_file_index(cx)?;
        let file = self.files.get(index)?;
        let path = file.path.as_unix_str();
        let file_name = if compact {
            file.path.file_name().unwrap_or(path).to_owned()
        } else {
            util::truncate_and_remove_front(path, 24)
        };

        let single = self.file_filter.is_some();
        let enabled = self.source_path(&file.path, cx).is_some();
        let mut row = h_flex().gap_0p5().min_w_0().when_else(
            single,
            |row| row.child(diff_header::jump_to_source(&self.editor, enabled, cx)),
            |row| row.flex_1(),
        );
        if self.files.len() > 1 && self.load_state == DiffLoad::Ready {
            let view = cx.weak_entity();
            let files = self.files.clone();
            let menu = PopoverMenu::new("commit-files")
                .anchor(gpui::Anchor::TopLeft)
                .menu(move |window, cx| {
                    let picker = FilePicker {
                        view: view.clone(),
                        files: files.clone(),
                        current: index,
                        selected: index,
                        matches: Vec::new(),
                    };
                    Some(cx.new(|cx| {
                        Picker::uniform_list(picker, window, cx)
                            .popover()
                            .initial_width(rems(24.))
                            .max_height(rems(20.))
                    }))
                });
            row = row.child(diff_header::file_navigation(
                &self.editor,
                index,
                self.files.len(),
                path.to_owned().into(),
                cx,
            ));
            if single {
                row = row.child(
                    menu.trigger(
                        IconButton::new("commit-file", IconName::ChevronDown)
                            .icon_size(IconSize::XSmall)
                            .aria_label(ui::t("Files"))
                            .tooltip(Tooltip::text(path.to_owned())),
                    ),
                );
            } else {
                row = row.child(
                    div().flex_1().min_w_0().overflow_hidden().child(
                        menu.trigger(
                            Button::new("commit-file", file_name)
                                .aria_label(path.to_owned())
                                .label_size(LabelSize::Small)
                                .truncate(true)
                                .end_icon(
                                    Icon::new(IconName::ChevronDown)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .tooltip(Tooltip::text(path.to_owned())),
                        ),
                    ),
                );
            }
        } else if !single {
            row = row.child(
                div()
                    .id("commit-file")
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(if compact { file_name } else { path.to_owned() })
                            .size(LabelSize::Small)
                            .truncate_start(),
                    )
                    .tooltip(Tooltip::text(path.to_owned())),
            );
        }
        Some(
            row.when(!single, |row| {
                row.child(diff_header::jump_to_source(&self.editor, enabled, cx))
            })
            .into_any_element(),
        )
    }
}

struct FilePicker {
    view: WeakEntity<CommitView>,
    files: Arc<[ChangedFile]>,
    current: usize,
    selected: usize,
    matches: Vec<usize>,
}

impl PickerDelegate for FilePicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "Commit files"
    }
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        ui::t("Files").into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_lowercase();
        self.selected = if query.is_empty() { self.current } else { 0 };
        self.matches = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| {
                (query.is_empty() || file.path.as_unix_str().to_lowercase().contains(&query))
                    .then_some(index)
            })
            .collect();
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(&index) = self.matches.get(self.selected) else {
            return;
        };
        self.view
            .update(cx, |view, cx| view.move_to_file(index, window, cx))
            .log_err();
        cx.emit(gpui::DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(gpui::DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let file_index = *self.matches.get(index)?;
        let file = self.files.get(file_index)?;
        let label = file.path.as_unix_str().to_owned();
        Some(
            ListItem::new(("commit-file-choice", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .aria_label(label.clone())
                .start_slot(
                    Icon::new(if file_index == self.current {
                        IconName::Check
                    } else {
                        IconName::File
                    })
                    .size(IconSize::Small),
                )
                .child(Label::new(label.clone()).truncate_start())
                .tooltip(Tooltip::text(label)),
        )
    }
}
