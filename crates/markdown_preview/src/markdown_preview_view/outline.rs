use super::*;
use gpui::{KeyDownEvent, ScrollStrategy, UniformListScrollHandle, uniform_list};
use markdown::parser::DocumentHeading;
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy)]
struct OutlineBounds {
    panel: gpui::Bounds<Pixels>,
    rail: gpui::Bounds<Pixels>,
}

impl OutlineBounds {
    fn contains(&self, position: gpui::Point<Pixels>) -> bool {
        self.panel.contains(&position) || self.rail.contains(&position)
    }

    fn heading_toward_panel(
        &self,
        origin: gpui::Point<Pixels>,
        position: gpui::Point<Pixels>,
    ) -> bool {
        if self.contains(position) {
            return true;
        }
        let target_x = self.panel.right() - px(3.);
        let width = f32::from(origin.x - target_x);
        if width <= 0. {
            return false;
        }
        let progress = f32::from(origin.x - position.x) / width;
        if !(0.0..=1.0).contains(&progress) {
            return false;
        }
        let top = origin.y + (self.panel.top() - origin.y) * progress - px(6.);
        let bottom = origin.y + (self.panel.bottom() - origin.y) * progress + px(6.);
        (top..=bottom).contains(&position.y)
    }
}

pub(super) struct Outline {
    focus: FocusHandle,
    _blur: Subscription,
    bounds: Rc<Cell<Option<OutlineBounds>>>,
    rail_position: Option<gpui::Point<Pixels>>,
    pending_close: Option<Task<()>>,
    pub(super) viewport: gpui::Size<Pixels>,
    open: bool,
    pub(super) active: usize,
    cursor: usize,
    list: UniformListScrollHandle,
    search: Option<(Entity<Editor>, Subscription)>,
    query: String,
    filtered: Option<Vec<usize>>,
    pub(super) headings: Arc<[DocumentHeading]>,
}

impl Outline {
    pub(super) fn new<H: OutlineHost>(window: &mut Window, cx: &mut Context<H>) -> Self {
        let focus = cx.focus_handle().tab_index(0).tab_stop(true);
        let blur = cx.on_focus_out(&focus, window, |this, _, _, cx| {
            this.set_outline_open(false, cx)
        });
        Self {
            focus,
            _blur: blur,
            bounds: Default::default(),
            rail_position: None,
            pending_close: None,
            viewport: Default::default(),
            open: false,
            active: 0,
            cursor: 0,
            list: UniformListScrollHandle::new(),
            search: None,
            query: String::new(),
            filtered: None,
            headings: Arc::default(),
        }
    }

    fn update_filter(&mut self) {
        let query = self.query.trim().to_lowercase();
        self.filtered = (!query.is_empty()).then(|| {
            self.headings
                .iter()
                .enumerate()
                .filter(|(_, heading)| heading.title.to_lowercase().contains(&query))
                .map(|(index, _)| index)
                .collect()
        });
        self.cursor = if self.filtered.is_some() {
            0
        } else {
            self.active
        };
        self.list
            .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
    }

    fn count(&self) -> usize {
        self.filtered.as_ref().map_or(self.headings.len(), Vec::len)
    }

    fn index(&self, row: usize) -> Option<usize> {
        match &self.filtered {
            Some(indices) => indices.get(row).copied(),
            None => (row < self.headings.len()).then_some(row),
        }
    }
}

pub(super) trait OutlineHost: Sized + 'static {
    fn outline(&self) -> &Outline;
    fn outline_mut(&mut self) -> &mut Outline;
    fn document_focus(&self, cx: &App) -> Option<FocusHandle>;
    fn headings(&self, cx: &App) -> Arc<[DocumentHeading]>;
    fn viewport(&self, cx: &App) -> gpui::Size<Pixels>;
    fn navigate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool;

    fn open_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !MarkdownPreviewSettings::get_global(cx).show_table_of_contents
            || self.outline().headings.is_empty()
        {
            return;
        }
        self.set_outline_open(true, cx);
        window.focus(&self.outline().focus, cx);
    }

    fn set_outline_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.outline().open == open {
            return;
        }
        self.outline_mut().open = open;
        self.outline_mut().pending_close = None;
        self.outline_mut().search = None;
        self.outline_mut().query.clear();
        self.outline_mut().update_filter();
        self.outline()
            .list
            .scroll_to_item_strict(self.outline().cursor, ScrollStrategy::Center);
        cx.notify();
    }

    fn leave_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.outline().open || self.outline().pending_close.is_some() {
            return;
        }
        let timer = cx.background_executor().clone();
        self.outline_mut().pending_close = Some(cx.spawn_in(window, async move |host, cx| {
            loop {
                timer.timer(Duration::from_millis(180)).await;
                let protecting = host
                    .update_in(cx, |host, window, cx| {
                        let outline = host.outline();
                        if !outline.open {
                            return false;
                        }
                        if outline.focus.contains_focused(window, cx)
                            || outline.bounds.get().is_some_and(|bounds| {
                                bounds.heading_toward_panel(
                                    outline
                                        .rail_position
                                        .unwrap_or_else(|| bounds.rail.center()),
                                    window.mouse_position(),
                                )
                            })
                        {
                            return true;
                        }
                        host.set_outline_open(false, cx);
                        false
                    })
                    .unwrap_or(false);
                if !protecting {
                    break;
                }
            }
        }));
    }

    fn search_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(ui::t("Find heading"), window, cx);
            editor
        });
        let sub = cx.subscribe(&editor, |this, editor, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.outline_mut().query = editor.read(cx).text(cx);
                this.outline_mut().update_filter();
                cx.notify();
            }
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.outline_mut().search = Some((editor, sub));
        cx.notify();
    }

    fn jump_outline(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.outline().index(row) else {
            return;
        };
        if !self.navigate(index, window, cx) {
            return;
        }
        self.outline_mut().active = index;
        self.set_outline_open(false, cx);
        if let Some(focus) = self.document_focus(cx) {
            window.focus(&focus, cx);
        }
    }

    fn outline_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if !self.outline().open {
            if matches!(key, "enter" | "space" | "down" | "up") {
                self.open_outline(window, cx);
            } else {
                return;
            }
        } else {
            let last = self.outline().count().saturating_sub(1);
            match key {
                "escape" => {
                    self.set_outline_open(false, cx);
                    if let Some(focus) = self.document_focus(cx) {
                        window.focus(&focus, cx);
                    }
                }
                "enter" => self.jump_outline(self.outline().cursor, window, cx),
                "/" if self.outline().search.is_none() => self.search_outline(window, cx),
                "up" => self.outline_mut().cursor = self.outline().cursor.saturating_sub(1),
                "down" => self.outline_mut().cursor = (self.outline().cursor + 1).min(last),
                "home" if self.outline().search.is_none() => self.outline_mut().cursor = 0,
                "end" if self.outline().search.is_none() => self.outline_mut().cursor = last,
                _ => return,
            }
            self.outline()
                .list
                .scroll_to_item(self.outline().cursor, ScrollStrategy::Nearest);
            cx.notify();
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn render_outline(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !MarkdownPreviewSettings::get_global(cx).show_table_of_contents {
            return None;
        }
        let headings = self.headings(cx);
        if !Arc::ptr_eq(&headings, &self.outline().headings) {
            self.outline_mut().headings = headings.clone();
            self.outline_mut().active = self.outline().active.min(headings.len().saturating_sub(1));
            self.outline_mut().update_filter();
        }
        if headings.is_empty() {
            self.outline_mut().open = false;
            return None;
        }
        let pane = self.viewport(cx);
        let height = if pane.height > px(0.) {
            pane.height
        } else {
            window.viewport_size().height
        };
        let width = if pane.width > px(0.) {
            pane.width
        } else {
            window.viewport_size().width
        };
        let max_marks = (f32::from(height * 0.32).min(144.) / 6.).floor().max(1.) as usize;
        let start = self
            .outline()
            .active
            .saturating_sub(max_marks / 2)
            .min(headings.len().saturating_sub(max_marks));
        let row_count = self.outline().count();
        let menu_height = (px(28.) * row_count.max(1) as f32)
            .min(height * 0.46)
            .min(px(320.));
        let rail_height = px(6.) * headings.len().min(max_marks) as f32 + px(8.);
        let overlay_height = if self.outline().open {
            rail_height.max(menu_height + px(42.))
        } else {
            rail_height
        };
        let colors = cx.theme().colors();
        let inactive_color = colors.text_muted.opacity(0.5);
        let current_color = colors.text_accent;
        let active = self.outline().active;
        let rail =
            v_flex()
                .id("document-outline-marks")
                .role(gpui::Role::Button)
                .aria_label(ui::t("Table of Contents"))
                .aria_expanded(self.outline().open)
                .debug_selector(|| "markdown-outline-marks".into())
                .w(px(26.))
                .min_h(px(24.))
                .py_1()
                .pr_1()
                .items_end()
                .justify_center()
                .cursor_pointer()
                .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, _| {
                    this.outline_mut().rail_position = Some(event.position)
                }))
                .on_click(cx.listener(|this, _, window, cx| this.open_outline(window, cx)))
                .tooltip(ui::Tooltip::text(ui::t("Table of Contents")))
                .children(headings.iter().skip(start).take(max_marks).enumerate().map(
                    |(row, h)| {
                        let ink = if start + row == active {
                            current_color
                        } else {
                            inactive_color
                        };
                        div().h(px(6.)).flex().items_center().child(
                            div()
                                .w(px(21. - f32::from(h.level) * 2.5))
                                .h(px(2.))
                                .rounded_full()
                                .bg(ink),
                        )
                    },
                ));
        let geometry = self.outline().bounds.clone();
        let wrapper = h_flex()
            .on_children_prepainted(move |bounds, _, _| {
                geometry.set(match bounds.as_slice() {
                    [panel, rail] => Some(OutlineBounds {
                        panel: *panel,
                        rail: *rail,
                    }),
                    _ => None,
                });
            })
            .id("document-outline")
            .occlude()
            .absolute()
            .right(px(9.))
            .top((height - overlay_height).max(px(0.)) * 0.5)
            .track_focus(&self.outline().focus)
            .rounded_sm()
            .focus_visible(|style| style.bg(cx.theme().colors().element_hover))
            .capture_key_down(cx.listener(Self::outline_key))
            .on_hover(cx.listener(|this, hovered, window, cx| {
                if *hovered {
                    this.outline_mut().pending_close = None;
                    if !this.outline().open {
                        this.outline_mut().rail_position = Some(window.mouse_position());
                        this.set_outline_open(true, cx);
                    }
                } else if !this.outline().focus.contains_focused(window, cx) {
                    this.leave_outline(window, cx);
                }
            }))
            .on_mouse_down_out(cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                if !this
                    .outline()
                    .bounds
                    .get()
                    .is_some_and(|bounds| bounds.contains(event.position))
                {
                    this.set_outline_open(false, cx);
                }
            }));
        let wrapper = if self.outline().open {
            let handle = window.window_handle();
            let intercept = cx.listener(move |this, event: &gpui::KeystrokeEvent, window, cx| {
                if this.outline().open
                    && event.keystroke.key == "escape"
                    && window.window_handle() == handle
                {
                    let focused = this.outline().focus.contains_focused(window, cx);
                    this.set_outline_open(false, cx);
                    if focused && let Some(focus) = this.document_focus(cx) {
                        window.focus(&focus, cx);
                    }
                    cx.stop_propagation();
                }
            });
            window.use_keyed_state(("outline-escape", cx.entity_id()), cx, |_, cx| {
                cx.intercept_keystrokes(intercept)
            });
            let header = h_flex().h(px(30.)).px_1().justify_between().map(|header| {
                if let Some((editor, _)) = &self.outline().search {
                    header.child(editor.clone())
                } else {
                    header
                        .child(
                            Label::new(ui::t("Table of Contents"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            IconButton::new("find-heading", IconName::MagnifyingGlass)
                                .icon_size(IconSize::Small)
                                .tooltip(ui::Tooltip::text(ui::t("Find heading")))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search_outline(window, cx)
                                })),
                        )
                }
            });
            let popup = v_flex()
                .elevation_2(cx)
                .p_1()
                .w((width - px(50.)).max(px(0.)).min(px(272.)))
                .child(header);
            let popup = if row_count == 0 {
                popup.child(
                    Label::new(ui::t("No matching headings"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            } else {
                popup.child(
                    uniform_list(
                        "document-outline-entries",
                        row_count,
                        cx.processor(|this, range: Range<usize>, _, cx| {
                            range
                                .filter_map(|row| {
                                    let index = this.outline().index(row)?;
                                    let h = this.outline().headings.get(index)?;
                                    Some(
                                        h_flex()
                                            .id(("heading", index))
                                            .role(gpui::Role::TreeItem)
                                            .aria_label(h.title.clone())
                                            .aria_level(h.level as usize)
                                            .aria_selected(index == this.outline().active)
                                            .debug_selector(|| {
                                                format!("markdown-outline-row-{index}")
                                            })
                                            .h(px(28.))
                                            .w_full()
                                            .rounded_sm()
                                            .pl(px(8. + f32::from(h.level.saturating_sub(1)) * 10.))
                                            .pr_2()
                                            .cursor_pointer()
                                            .when(row == this.outline().cursor, |el| {
                                                el.bg(cx.theme().colors().element_selected)
                                            })
                                            .hover(|el| el.bg(cx.theme().colors().element_hover))
                                            .child(
                                                Label::new(h.title.clone())
                                                    .truncate()
                                                    .size(LabelSize::Small)
                                                    .color(if index == this.outline().active {
                                                        Color::Accent
                                                    } else {
                                                        Color::Default
                                                    }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.jump_outline(row, window, cx)
                                            })),
                                    )
                                })
                                .collect()
                        }),
                    )
                    .h(menu_height)
                    .w_full()
                    .track_scroll(&self.outline().list),
                )
            };
            wrapper.child(popup)
        } else {
            wrapper
        };
        Some(wrapper.child(rail).into_any_element())
    }
}

impl OutlineHost for MarkdownPreviewView {
    fn outline(&self) -> &Outline {
        &self.outline
    }
    fn outline_mut(&mut self) -> &mut Outline {
        &mut self.outline
    }
    fn document_focus(&self, _: &App) -> Option<FocusHandle> {
        Some(self.focus_handle.clone())
    }
    fn headings(&self, cx: &App) -> Arc<[DocumentHeading]> {
        self.markdown
            .read(cx)
            .parsed_markdown_snapshot()
            .headings
            .clone()
    }
    fn viewport(&self, _: &App) -> gpui::Size<Pixels> {
        self.scroll_handle.bounds().size
    }
    fn navigate(&mut self, index: usize, _: &mut Window, cx: &mut Context<Self>) -> bool {
        let md = self.markdown.read(cx);
        if md.is_parsing()
            || !Arc::ptr_eq(
                &self.outline.headings,
                &md.parsed_markdown_snapshot().headings,
            )
        {
            return false;
        }
        let Some(heading) = self.outline.headings.get(index) else {
            return false;
        };
        self.markdown.update(cx, |md, cx| {
            md.align_heading_to_viewport(heading.source_offset, cx)
        });
        true
    }
}

struct SourceOutline {
    editor: WeakEntity<Editor>,
    outline: Outline,
    revision: Option<usize>,
    parsed_revision: Option<usize>,
    parse: Option<Task<()>>,
    _subscription: Subscription,
}

struct SourceAddon(Entity<SourceOutline>);

impl editor::Addon for SourceAddon {
    fn render_document_overlay(&self, _: &App) -> Option<AnyElement> {
        Some(self.0.clone().into_any_element())
    }
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub(super) fn install_source_outline(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
    if !editor.read(cx).mode().is_full() || editor.read(cx).addon::<SourceAddon>().is_some() {
        return;
    }
    let view = cx.new(|cx| SourceOutline {
        editor: editor.downgrade(),
        outline: Outline::new(window, cx),
        revision: None,
        parsed_revision: None,
        parse: None,
        _subscription: cx.subscribe(editor, |_, _, event, cx| {
            if matches!(
                event,
                EditorEvent::BufferEdited
                    | EditorEvent::ScrollPositionChanged { .. }
                    | EditorEvent::Reparsed(_)
            ) {
                cx.notify();
            }
        }),
    });
    editor.update(cx, |editor, cx| {
        editor.register_addon(SourceAddon(view));
        cx.notify();
    });
}

pub(super) fn open_source_outline(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
    let addon = editor
        .read(cx)
        .addon::<SourceAddon>()
        .map(|addon| addon.0.clone());
    if let Some(view) = addon {
        view.update(cx, |this, cx| this.open_outline(window, cx));
    }
}

impl OutlineHost for SourceOutline {
    fn outline(&self) -> &Outline {
        &self.outline
    }
    fn outline_mut(&mut self) -> &mut Outline {
        &mut self.outline
    }
    fn document_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.editor.upgrade()?.focus_handle(cx))
    }
    fn headings(&self, _: &App) -> Arc<[DocumentHeading]> {
        self.outline.headings.clone()
    }
    fn viewport(&self, cx: &App) -> gpui::Size<Pixels> {
        self.editor
            .upgrade()
            .and_then(|e| e.read(cx).last_bounds().map(|b| b.size))
            .unwrap_or_default()
    }
    fn navigate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(editor) = self.editor.upgrade() else {
            return false;
        };
        let Some(heading) = self.outline.headings.get(index) else {
            return false;
        };
        if self.parsed_revision != Some(editor.read(cx).buffer().read(cx).read(cx).edit_count()) {
            return false;
        }
        let cursor = MultiBufferOffset(heading.source_offset);
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::top()),
                window,
                cx,
                |s| s.select_ranges([cursor..cursor]),
            )
        });
        true
    }
}

impl Render for SourceOutline {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(editor) = self.editor.upgrade() else {
            return gpui::Empty.into_any_element();
        };
        let display = editor.update(cx, |editor, cx| editor.display_snapshot(cx));
        let buffer = display.buffer_snapshot();
        let Some(single) = buffer.as_singleton() else {
            return gpui::Empty.into_any_element();
        };
        if single
            .language()
            .is_some_and(|language| language.name() != "Markdown")
        {
            return gpui::Empty.into_any_element();
        }
        let top = editor
            .read(cx)
            .multi_buffer_visible_range(&display, cx)
            .start;
        let offset = editor::ToOffset::to_offset(&top, buffer);
        let controls = div().absolute().inset_0().when(offset.0 > 0, |container| {
            let editor = editor.clone();
            container.child(back_to_top_button(cx, move |_, window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.set_scroll_position(Default::default(), window, cx);
                    window.focus(&editor.focus_handle(cx), cx);
                });
            }))
        });
        if !MarkdownPreviewSettings::get_global(cx).show_table_of_contents {
            return controls.into_any_element();
        }
        let revision = buffer.edit_count();
        if self.revision != Some(revision) {
            let initial = self.revision.is_none();
            self.revision = Some(revision);
            let snapshot = single.clone();
            let executor = cx.background_executor().clone();
            let parse = cx.background_spawn(async move {
                if !initial {
                    executor.timer(REPARSE_DEBOUNCE).await;
                }
                markdown::parser::document_headings(&snapshot.text())
            });
            self.parse = Some(cx.spawn(async move |this, cx| {
                let headings = parse.await;
                if let Some(this) = this.upgrade() {
                    this.update(cx, |this, cx| {
                        if this.revision == Some(revision) {
                            this.outline.headings = headings;
                            this.parsed_revision = Some(revision);
                            this.outline.update_filter();
                            cx.notify();
                        }
                    });
                }
            }));
        }
        self.outline.active = self
            .outline
            .headings
            .partition_point(|h| h.source_offset <= offset.0)
            .saturating_sub(1);
        controls
            .children(self.render_outline(window, cx))
            .into_any_element()
    }
}
