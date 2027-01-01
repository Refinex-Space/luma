use super::{Anchor, Editor, EditorEvent, PasteFromHistory, Selection};
use gpui::{
    ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Role,
    ScrollHandle, WeakEntity,
};
use std::{collections::BTreeSet, sync::Arc};
use ui::{ModalFooter, ModalHeader, TintColor, Tooltip, prelude::*};
use workspace::{
    ModalView, MultiWorkspaceEvent, Workspace,
    paste_history::{PasteHistory, Source},
};

impl Editor {
    fn clipboard_source(
        &self,
        id: gpui::EntityId,
        cx: &App,
    ) -> Option<(Entity<Workspace>, Source)> {
        if !self.supports_text_paste(cx) {
            return None;
        }
        let workspace = self.workspace()?;
        let owner = workspace.read(cx);
        let project = self.project()?;
        if owner.project() != project
            || owner.persistence_suspended()
            || project.read(cx).is_read_only(cx)
            || owner.active_item(cx)?.item_id() != id
            || owner.multi_workspace().is_some_and(|multi| {
                multi
                    .upgrade()
                    .is_none_or(|multi| multi.read(cx).workspace() != &workspace)
            })
        {
            return None;
        }
        let buffer = self.buffer.read(cx).as_singleton()?;
        let source = Source::for_buffer(project, &buffer, cx)?;
        Some((workspace, source))
    }

    pub(super) fn remember_clipboard_item(
        &self,
        item: &ClipboardItem,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_focused(window) {
            return;
        }
        if let Some((workspace, source)) = self.clipboard_source(cx.entity_id(), cx) {
            workspace
                .read(cx)
                .paste_history()
                .clone()
                .update(cx, |history, cx| history.record(source, item, cx));
        }
    }

    pub(super) fn paste_from_history(
        &mut self,
        _: &PasteFromHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_focused(window) || self.marked_text_ranges(cx).is_some() {
            cx.propagate();
            return;
        }
        let Some((workspace, source)) = self.clipboard_source(cx.entity_id(), cx) else {
            return;
        };
        let target = Target {
            editor: cx.weak_entity(),
            workspace: workspace.downgrade(),
            source,
            edits: self.buffer.read(cx).read(cx).edit_count(),
            buffer: self.buffer.entity_id(),
            selections: self.selections.disjoint_anchors_arc(),
        };
        window.defer(cx, move |window, cx| {
            let Some(editor) = target.current(cx) else {
                return;
            };
            if !editor.read(cx).is_focused(window) {
                return;
            }
            workspace.update(cx, |owner, cx| {
                if owner.has_active_modal(window, cx) {
                    return;
                }
                let history = owner.paste_history().clone();
                let project = owner.project().clone();
                let multi = owner.multi_workspace().and_then(WeakEntity::upgrade);
                owner.toggle_modal(window, cx, |window, cx| {
                    let chooser = Chooser::new(target, history, &workspace, &editor, window, cx);
                    if let Some(multi) = multi {
                        cx.subscribe(&multi, |this, _, event: &MultiWorkspaceEvent, cx| {
                            if matches!(
                                event,
                                MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                                    | MultiWorkspaceEvent::WorkspaceRemoved(_)
                            ) && this.target.current(cx).is_none()
                            {
                                this.close(cx);
                            }
                        })
                        .detach();
                    }
                    cx.subscribe(&project, |this, _, event, cx| {
                        if matches!(
                            event,
                            project::Event::RemoteIdChanged(_) | project::Event::Closed
                        ) || matches!(
                            event,
                            project::Event::WorktreeRemoved(_)
                                | project::Event::WorktreeUpdatedEntries(..)
                        ) && this.target.current(cx).is_none()
                        {
                            this.close(cx);
                        }
                    })
                    .detach();
                    chooser
                });
            });
        });
    }
}

struct Target {
    workspace: WeakEntity<Workspace>,
    editor: WeakEntity<Editor>,
    source: Source,
    buffer: gpui::EntityId,
    edits: usize,
    selections: Arc<[Selection<Anchor>]>,
}

impl Target {
    fn current(&self, cx: &App) -> Option<Entity<Editor>> {
        let editor = self.editor.upgrade()?;
        let view = editor.read(cx);
        let (workspace, source) = view.clipboard_source(editor.entity_id(), cx)?;
        (workspace.downgrade() == self.workspace
            && source == self.source
            && view.buffer.entity_id() == self.buffer
            && view.buffer.read(cx).read(cx).edit_count() == self.edits
            && view.selections.disjoint_anchors() == self.selections.as_ref())
        .then_some(editor)
    }
}

struct Chooser {
    target: Target,
    history: Entity<PasteHistory>,
    focus: FocusHandle,
    filter: Entity<Editor>,
    visible: Vec<usize>,
    selected: BTreeSet<usize>,
    cursor: usize,
    anchor: usize,
    list: ScrollHandle,
    preview: ScrollHandle,
    closed: bool,
}

impl Chooser {
    fn new(
        target: Target,
        history: Entity<PasteHistory>,
        workspace: &Entity<Workspace>,
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            let mut field = Editor::single_line(window, cx);
            field.set_show_edit_predictions(Some(false), window, cx);
            field.set_placeholder_text(ui::t("Filter by file or text"), window, cx);
            field
        });
        cx.subscribe(&filter, |this, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.refresh(0, cx);
            }
        })
        .detach();
        cx.observe(&history, |this, _, cx| {
            if this.closed {
                return;
            }
            // Deletion or privacy changes must never turn an outstanding Enter
            // into confirmation of a different row.
            let selected = std::mem::take(&mut this.selected);
            let cursor = this.visible.get(this.cursor).copied();
            let anchor = this.visible.get(this.anchor).copied();
            this.refresh(this.cursor, cx);
            if selected.is_empty() {
                this.selected.clear();
            } else {
                if !selected.iter().all(|id| this.visible.contains(id)) {
                    this.close(cx);
                    return;
                }
                this.selected = selected;
                let locate =
                    |id: Option<usize>| this.visible.iter().position(|item| Some(*item) == id);
                this.cursor = locate(cursor)
                    .or_else(|| {
                        this.visible
                            .iter()
                            .position(|item| this.selected.contains(item))
                    })
                    .unwrap_or_default();
                this.anchor = locate(anchor).unwrap_or(this.cursor);
                this.list.scroll_to_item(this.cursor);
            }
        })
        .detach();
        cx.subscribe(editor, |this, _, event, cx| {
            if matches!(
                event,
                EditorEvent::BufferEdited
                    | EditorEvent::SelectionsChanged { .. }
                    | EditorEvent::FileHandleChanged
                    | EditorEvent::CapabilityChanged
            ) {
                this.close(cx);
            }
        })
        .detach();
        cx.subscribe(workspace, |this, _, event, cx| {
            if matches!(
                event,
                workspace::Event::ActiveItemChanged | workspace::Event::ItemRemoved { .. }
            ) && this.target.current(cx).is_none()
            {
                this.close(cx);
            }
        })
        .detach();
        if let Some(trust) = project::trusted_worktrees::TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, _, cx| {
                if this.target.current(cx).is_none() {
                    this.close(cx);
                }
            })
            .detach();
        }
        cx.observe_global::<settings::SettingsStore>(|this, cx| {
            if this.target.current(cx).is_none() {
                this.close(cx);
            }
        })
        .detach();
        let mut chooser = Self {
            target,
            history,
            focus: cx.focus_handle(),
            filter,
            visible: Vec::new(),
            selected: BTreeSet::new(),
            cursor: 0,
            anchor: 0,
            list: ScrollHandle::new(),
            preview: ScrollHandle::new(),
            closed: false,
        };
        chooser.refresh(0, cx);
        chooser
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.closed {
            self.closed = true;
            self.visible.clear();
            self.selected.clear();
            cx.emit(DismissEvent);
        }
    }

    fn refresh(&mut self, index: usize, cx: &mut Context<Self>) {
        let query = self.filter.read(cx).text(cx).to_lowercase();
        self.visible = self
            .history
            .read(cx)
            .items(cx)
            .filter(|clip| {
                query.is_empty()
                    || clip.source.display_path().to_lowercase().contains(&query)
                    || clip.text().to_lowercase().contains(&query)
            })
            .map(|clip| clip.id)
            .collect();
        self.select(
            index.min(self.visible.len().saturating_sub(1)),
            false,
            false,
            cx,
        );
    }

    fn select(&mut self, index: usize, range: bool, toggle: bool, cx: &mut Context<Self>) {
        self.cursor = index;
        if !toggle {
            self.selected.clear();
        }
        if let Some(&id) = self.visible.get(index) {
            if range {
                if let Some(ids) = self
                    .visible
                    .get(self.anchor.min(index)..=self.anchor.max(index))
                {
                    self.selected.extend(ids.iter().copied());
                }
            } else {
                self.anchor = index;
                if !toggle || !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
            }
            self.list.scroll_to_item(index);
        }
        self.preview.set_offset(gpui::Point::default());
        cx.notify();
    }

    fn confirmed(&mut self, plain: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.closed || self.selected.is_empty() || !self.focus.contains_focused(window, cx) {
            return;
        }
        let Some(editor) = self.target.current(cx) else {
            return self.close(cx);
        };
        let Some(item) = self
            .history
            .update(cx, |history, cx| history.take_selection(&self.selected, cx))
        else {
            return self.close(cx);
        };
        self.close(cx);
        editor.update(cx, |editor, cx| {
            if plain {
                editor.paste_plain_item(&item, window, cx);
            } else {
                editor.paste_item(&item, window, cx);
            }
        });
    }

    fn remove(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.selected.is_empty() {
            return;
        }
        let removed = std::mem::take(&mut self.selected);
        self.history
            .update(cx, |history, cx| history.remove(&removed, cx));
        self.refresh(self.cursor, cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let editing = self.filter.focus_handle(cx).is_focused(window);
        let root = self.focus.is_focused(window);
        if self.closed || editing && self.filter.read(cx).marked_text_ranges(cx).is_some() {
            return;
        }
        let primary = modifiers.control || modifiers.platform;
        let last = self.visible.len().saturating_sub(1);
        match key {
            "escape" => self.close(cx),
            "f" if primary && !modifiers.alt => self.filter.focus_handle(cx).focus(window, cx),
            "a" if primary && root => {
                self.selected = self.visible.iter().copied().collect();
                cx.notify();
            }
            "enter" if root || editing => self.confirmed(modifiers.alt, window, cx),
            "up" | "down" | "pageup" | "pagedown" | "home" | "end"
                if root || editing && !matches!(key, "home" | "end") =>
            {
                let index = match key {
                    "up" => self.cursor.checked_sub(1).unwrap_or(last),
                    "down" => {
                        if self.cursor == last {
                            0
                        } else {
                            self.cursor + 1
                        }
                    }
                    "pageup" => self.cursor.saturating_sub(5),
                    "pagedown" => (self.cursor + 5).min(last),
                    "home" => 0,
                    _ => last,
                };
                self.select(index, modifiers.shift, false, cx);
            }
            "delete" | "backspace" if root => self.remove(cx),
            "space" if root && primary => self.select(self.cursor, false, true, cx),
            _ if root && !primary && !modifiers.alt => {
                if let Ok(digit) = key.parse::<usize>()
                    && digit <= 9
                    && !modifiers.shift
                {
                    let index = if digit == 0 { 9 } else { digit - 1 };
                    if self.visible.get(index).is_some() {
                        self.select(index, false, false, cx);
                        self.confirmed(false, window, cx);
                    }
                } else if let Some(text) = &event.keystroke.key_char
                    && text.chars().all(|c| !c.is_control())
                {
                    self.filter.update(cx, |editor, cx| {
                        editor.focus_handle(cx).focus(window, cx);
                        editor.insert(text, window, cx);
                    });
                } else {
                    return;
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    fn row(&self, id: usize, index: usize, text: &str, path: &str, cx: &Context<Self>) -> Div {
        let selected = self.selected.contains(&id);
        let number = if index < 10 {
            ((index + 1) % 10).to_string()
        } else {
            String::new()
        };
        let first = text.chars().take(140).collect::<String>();
        let first = first.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if first.is_empty() {
            ui::t("Whitespace").to_owned()
        } else {
            first
        };
        let colors = cx.theme().colors();
        h_flex().w_full().h_7().flex_none().child(
            h_flex()
                .id(("paste-item", id))
                .debug_selector(move || format!("paste-history-row-{index}"))
                .role(Role::ListBoxOption)
                .aria_selected(selected)
                .aria_label(format!("{number} {title} · {path}"))
                .size_full()
                .px_2()
                .gap_2()
                .rounded_sm()
                .cursor_pointer()
                .when(selected, |row| row.bg(colors.element_selected))
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.element_hover))
                })
                .child(
                    div().w_4().flex_none().child(
                        Label::new(number)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .child(
                    file_icons::FileIcons::get_icon(std::path::Path::new(path), cx)
                        .map(Icon::from_path)
                        .unwrap_or_else(|| Icon::new(IconName::File))
                        .size(IconSize::Small),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(Label::new(title).truncate()),
                )
                .child(
                    div().max_w(relative(0.34)).overflow_hidden().child(
                        Label::new(path.to_owned())
                            .size(LabelSize::Small)
                            .truncate_middle()
                            .color(Color::Muted),
                    ),
                )
                .on_click(
                    cx.listener(move |this, click: &gpui::ClickEvent, window, cx| {
                        if this.visible.get(index) != Some(&id) {
                            return;
                        }
                        let mods = click.modifiers();
                        this.focus.focus(window, cx);
                        this.select(index, mods.shift, mods.control || mods.platform, cx);
                        if click.click_count() > 1 {
                            this.confirmed(false, window, cx);
                        }
                    }),
                ),
        )
    }
}

impl Focusable for Chooser {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<DismissEvent> for Chooser {}
impl ModalView for Chooser {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Render for Chooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.closed || self.target.current(cx).is_none() {
            self.close(cx);
            return div();
        }
        let viewport = window.viewport_size();
        let width = px(658.).min(viewport.width * 0.94);
        let height = px(562.)
            .min(viewport.height * 0.78)
            .min((viewport.height - rems(6.).to_pixels(window.rem_size())).max(px(0.)));
        let compact = width < px(480.);
        let colors = cx.theme().colors();
        let mut rows = Vec::new();
        let mut preview = String::new();
        let mut clipped = false;
        let mut count = 0;
        let mut bytes = 0usize;
        const PREVIEW_BYTES: usize = 8 * 1024;
        for clip in self.history.read(cx).items(cx) {
            count += 1;
            let Some(&id) = self.visible.get(rows.len()) else {
                continue;
            };
            if clip.id != id {
                continue;
            }
            rows.push(self.row(
                clip.id,
                rows.len(),
                clip.text(),
                clip.source.display_path(),
                cx,
            ));
            if self.selected.contains(&id) {
                if !preview.is_empty() {
                    preview.push('\n');
                    bytes += 1;
                }
                let text = clip.text();
                bytes += text.len();
                let limit = PREVIEW_BYTES.saturating_sub(preview.len()).min(text.len());
                let boundary = text.floor_char_boundary(limit);
                if let Some(part) = text.get(..boundary) {
                    preview.push_str(part);
                }
                clipped |= boundary < text.len();
            }
        }
        let has_selection = !self.selected.is_empty();
        let filter_focus = self.filter.focus_handle(cx).tab_index(0).tab_stop(true);
        let filter = h_flex()
            .id("paste-filter")
            .role(Role::TextInput)
            .aria_label(ui::t("Filter by file or text"))
            .track_focus(&filter_focus)
            .h_7()
            .flex_1()
            .min_w_0()
            .px_1p5()
            .gap_1()
            .border_1()
            .rounded_md()
            .border_color(colors.border_variant)
            .bg(colors.editor_background)
            .focus(|style| style.border_color(colors.border_focused))
            .on_click(
                cx.listener(|this, _, window, cx| this.filter.focus_handle(cx).focus(window, cx)),
            )
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w_0().child(self.filter.clone()));
        let tools = h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .p_2()
            .child(filter)
            .child(
                IconButton::new("paste-remove", IconName::Trash)
                    .aria_label(ui::t("Remove selected entries"))
                    .tooltip(Tooltip::text(ui::t("Remove selected entries")))
                    .tab_index(0_isize)
                    .disabled(!has_selection)
                    .on_click(cx.listener(|this, _, _, cx| this.remove(cx))),
            )
            .child(
                div().debug_selector(|| "paste-history-clear".into()).child(
                    Button::new("paste-clear", ui::t("Clear all"))
                        .tab_index(0_isize)
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selected.clear();
                            this.history.update(cx, |history, cx| history.clear(cx))
                        })),
                ),
            );
        let empty = if count == 0 {
            ui::t("Nothing copied in this workspace")
        } else {
            ui::t("No matching entries")
        };
        let entries = v_flex()
            .id("paste-entries")
            .role(Role::ListBox)
            .aria_label(ui::t("Clipboard history"))
            .w_full()
            .flex_1()
            .min_h_0()
            .p_1()
            .track_scroll(&self.list)
            .overflow_y_scroll()
            .when(rows.is_empty(), |list| {
                list.items_center()
                    .justify_center()
                    .child(Label::new(empty).color(Color::Muted))
            })
            .children(rows);
        let preview_label = if clipped {
            ui::t("Preview truncated")
        } else {
            ui::t("Preview")
        };
        let preview = v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .border_t_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .justify_between()
                    .flex_none()
                    .w_full()
                    .px_3()
                    .py_1()
                    .child(
                        Label::new(preview_label)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!("{} / {count}  ·  {bytes} B", self.selected.len()))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                div()
                    .id("paste-preview")
                    .role(Role::Group)
                    .aria_label(preview_label)
                    .bg(colors.editor_background)
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .overflow_scroll()
                    .track_scroll(&self.preview)
                    .px_3()
                    .py_2()
                    .font_buffer(cx)
                    .text_sm()
                    .child(preview),
            );
        let footer = ModalFooter::new().end_slot(
            h_flex()
                .gap_2()
                .when(!compact, |actions| {
                    actions.child(
                        Button::new("paste-cancel", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )
                })
                .child(
                    Button::new("paste-plain", ui::t("Paste as Plain Text"))
                        .tab_index(0_isize)
                        .disabled(!has_selection)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirmed(true, window, cx)),
                        ),
                )
                .child(
                    Button::new("paste-confirm", ui::t("Paste"))
                        .tab_index(0_isize)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .disabled(!has_selection)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirmed(false, window, cx)),
                        ),
                ),
        );
        v_flex()
            .w(width)
            .h(height)
            .elevation_3(cx)
            .overflow_hidden()
            .child(
                v_flex()
                    .id("paste-history")
                    .key_context("PasteHistory")
                    .role(Role::Dialog)
                    .aria_label(ui::t("Choose Content to Paste"))
                    .size_full()
                    .track_focus(&self.focus)
                    .capture_key_down(cx.listener(Self::key_down))
                    .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.close(cx)))
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.confirmed(false, window, cx)
                    }))
                    .child(
                        ModalHeader::new()
                            .icon(Icon::new(IconName::Copy).color(Color::Muted))
                            .show_dismiss_button(compact)
                            .headline(ui::t("Choose Content to Paste")),
                    )
                    .child(tools)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(entries)
                            .child(preview),
                    )
                    .child(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Copy, CopyAndTrim, Cut, Paste, PastePlainText, Undo,
        test::editor_lsp_test_context::EditorLspTestContext,
    };
    use gpui::TestAppContext;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

    async fn setup(cx: &mut TestAppContext) -> EditorLspTestContext {
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            let owner = workspace.read(cx);
            let store = owner.project().read(cx).worktree_store();
            let path = owner.active_project_path(cx).expect("source");
            trusted_worktrees::init(Default::default(), cx);
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        collections::HashSet::from_iter([PathTrust::Worktree(path.worktree_id)]),
                        cx,
                    );
                });
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("keys");
            cx.bind_keys(bindings);
        });
        cx.run_until_parked();
        cx
    }

    fn history(cx: &mut EditorLspTestContext) -> Vec<String> {
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            workspace
                .read(cx)
                .paste_history()
                .read(cx)
                .items(cx)
                .map(|item| item.text().to_owned())
                .collect()
        })
    }

    fn dialog(cx: &mut EditorLspTestContext) -> Option<Entity<Chooser>> {
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| workspace.read(cx).active_modal(cx))
    }

    fn open(cx: &mut EditorLspTestContext) -> Entity<Chooser> {
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-v"
        } else {
            "ctrl-shift-v"
        });
        cx.run_until_parked();
        dialog(cx).expect("paste history")
    }

    #[gpui::test]
    async fn paste_history_external_updates_do_not_reselect_an_empty_selection(
        cx: &mut TestAppContext,
    ) {
        let mut cx = setup(cx).await;
        for value in ["«firstˇ»", "«secondˇ»"] {
            cx.set_state(value);
            cx.dispatch_action(Copy);
        }
        cx.set_state("hereˇ");
        let picker = open(&mut cx);
        cx.update(|_, cx| {
            picker.update(cx, |picker, cx| {
                picker.select(0, false, true, cx);
                assert!(picker.selected.is_empty());
                let id = picker.visible.last().copied().expect("entry");
                picker
                    .history
                    .update(cx, |history, cx| history.remove(&BTreeSet::from([id]), cx));
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_editor_state("hereˇ");
        cx.update(|_, cx| assert!(picker.read(cx).selected.is_empty()));
        cx.simulate_keystrokes("escape");
    }

    #[gpui::test]
    async fn paste_history_shared_project_hides_and_discards_local_items(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        cx.set_state("«localˇ»");
        cx.dispatch_action(Copy);
        open(&mut cx);
        let owner = cx.workspace.clone();
        cx.update(|_, cx| {
            let project = owner.read(cx).project().clone();
            project.update(cx, |project, cx| {
                project.mark_as_collab_for_testing();
                cx.emit(project::Event::RemoteIdChanged(Some(0)));
            });
        });
        cx.run_until_parked();
        assert!(history(&mut cx).is_empty());
        assert!(dialog(&mut cx).is_none());
        cx.dispatch_action(Copy);
        assert!(history(&mut cx).is_empty());
    }

    #[gpui::test]
    async fn paste_history_pointer_accept_clear_and_restore_focus(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        cx.set_state("«tertiaryˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("«secondˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("hereˇ");
        open(&mut cx);
        let position = cx
            .debug_bounds("paste-history-row-1")
            .expect("second row")
            .center();
        cx.simulate_click(position, gpui::Modifiers::none());
        cx.simulate_event(gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position,
            modifiers: gpui::Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position,
            modifiers: gpui::Modifiers::none(),
            click_count: 2,
        });
        cx.run_until_parked();
        assert!(dialog(&mut cx).is_none());
        cx.assert_editor_state("heretertiaryˇ");
        cx.update_editor(|editor, window, _| assert!(editor.is_focused(window)));
        open(&mut cx);
        let clear = cx
            .debug_bounds("paste-history-clear")
            .expect("clear button")
            .center();
        cx.simulate_click(clear, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(history(&mut cx).is_empty());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update_editor(|editor, window, _| assert!(editor.is_focused(window)));
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("second")
        );
    }

    #[gpui::test]
    async fn paste_history_lost_selection_cannot_retarget_another_entry(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        for value in ["«firstˇ»", "«secondˇ»", "«thirdˇ»"] {
            cx.set_state(value);
            cx.dispatch_action(Copy);
        }
        cx.set_state("hereˇ");
        let picker = open(&mut cx);
        cx.simulate_keystrokes("shift-down");
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            let history = workspace.read(cx).paste_history().clone();
            let id = picker
                .read(cx)
                .selected
                .first()
                .copied()
                .expect("selection");
            history.update(cx, |history, cx| history.remove(&BTreeSet::from([id]), cx));
        });
        cx.run_until_parked();
        assert!(dialog(&mut cx).is_none(), "stale multi-selection");
        cx.update(|window, cx| picker.update(cx, |picker, cx| picker.confirmed(false, window, cx)));
        cx.assert_editor_state("hereˇ");
    }

    #[gpui::test]
    async fn paste_history_multi_selection_filter_and_single_undo(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        cx.set_state("«aβˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("«tailˇ»");
        cx.dispatch_action(Cut);
        cx.assert_editor_state("ˇ");
        cx.set_state("«  trim\n  nextˇ»");
        cx.dispatch_action(CopyAndTrim);
        assert_eq!(history(&mut cx), ["trim\nnext", "tail", "aβ"]);
        cx.set_state("pˇq");
        cx.write_to_clipboard(ClipboardItem::new_string("outside".into()));
        let picker = open(&mut cx);
        cx.simulate_keystrokes("shift-down");
        cx.update(|_, cx| assert_eq!(picker.read(cx).selected.len(), 2));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_editor_state("ptrim\nnext\ntailˇq");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("outside")
        );
        cx.dispatch_action(Undo);
        cx.assert_editor_state("pˇq");
        let picker = open(&mut cx);
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("β");
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(picker.read(cx).visible.len(), 1));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_editor_state("paβˇq");
        assert_eq!(history(&mut cx).first().map(String::as_str), Some("aβ"));
    }

    #[gpui::test]
    async fn paste_history_retains_cursor_metadata_and_plain_text_stays_literal(
        cx: &mut TestAppContext,
    ) {
        let mut cx = setup(cx).await;
        cx.set_state("«甲ˇ»/«βˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("aˇ bˇ");
        open(&mut cx);
        cx.simulate_keystrokes("1");
        cx.run_until_parked();
        cx.assert_editor_state("a甲ˇ bβˇ");

        cx.set_state("wˇord");
        cx.dispatch_action(Copy);
        cx.set_state("pˇq");
        cx.dispatch_action(PastePlainText);
        cx.assert_editor_state("pword\nˇq");
        cx.set_state("pˇq");
        open(&mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_editor_state("word\npˇq");
        cx.set_state("aˇb");
        open(&mut cx);
        cx.simulate_keystrokes("alt-enter");
        cx.run_until_parked();
        cx.assert_editor_state("aword\nˇb");
    }

    #[gpui::test]
    async fn paste_history_dismiss_delete_stale_and_password_context(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        cx.set_state("«safeˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("«otherˇ»");
        cx.dispatch_action(Copy);
        cx.set_state("hereˇ");
        open(&mut cx);
        cx.simulate_keystrokes("delete");
        cx.run_until_parked();
        assert_eq!(history(&mut cx), ["safe"]);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.assert_editor_state("hereˇ");
        let picker = open(&mut cx);
        cx.update_editor(|editor, window, cx| editor.insert("!", window, cx));
        cx.run_until_parked();
        assert!(dialog(&mut cx).is_none());
        cx.update(|window, cx| picker.update(cx, |picker, cx| picker.confirmed(false, window, cx)));
        cx.assert_editor_state("here!ˇ");
        cx.set_state("«maskedˇ»");
        cx.update_editor(|editor, _, cx| editor.set_masked(true, cx));
        cx.dispatch_action(Copy);
        cx.dispatch_action(PasteFromHistory);
        cx.run_until_parked();
        assert!(dialog(&mut cx).is_none());
        assert_eq!(history(&mut cx), ["safe"]);
        cx.update_editor(|editor, _, cx| {
            editor.set_masked(false, cx);
            editor.set_read_only(true);
        });
        cx.dispatch_action(PasteFromHistory);
        cx.run_until_parked();
        assert!(dialog(&mut cx).is_none());
    }

    #[gpui::test]
    async fn paste_plain_text_does_not_convert_urls_or_capture_system_text(
        cx: &mut TestAppContext,
    ) {
        let mut cx = setup(cx).await;
        let markdown = language::Language::new(
            language::LanguageConfig {
                name: "Markdown".into(),
                ..Default::default()
            },
            None,
        );
        cx.update_buffer(|buffer, cx| buffer.set_language(Some(Arc::new(markdown)), cx));
        let url = "https://example.invalid";
        cx.write_to_clipboard(ClipboardItem::new_string(url.into()));
        cx.set_state("«labelˇ»");
        cx.dispatch_action(Paste);
        assert!(cx.update_editor(|editor, _, cx| editor.text(cx).contains("[label]")));
        cx.set_state("«labelˇ»");
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-alt-shift-v"
        } else {
            "ctrl-alt-shift-v"
        });
        cx.assert_editor_state("https://example.invalidˇ");
        assert!(history(&mut cx).is_empty());
    }
}
