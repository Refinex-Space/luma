use editor::{
    Editor, EditorSettings, MultiBufferOffset, SelectionEffects, actions::FindAllReferences,
    scroll::Autoscroll,
};
use file_icons::FileIcons;
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, HighlightStyle, ScrollStrategy,
    StyledText, Subscription, UniformListScrollHandle, WeakEntity, container_query, uniform_list,
};
use language::{Buffer, BufferEvent};
use project::Search;
use settings::Settings;
use std::ops::Range;
use text::{Anchor, Bias, ToOffset};
use ui::{
    ContextMenu, KeyBinding, KeyBindingStyle, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};
use workspace::{
    HideStatusItem, SplitDirection, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};
use zed_actions::search::{
    FindInFiles, OpenFindInFiles, ReplaceInFiles, SearchEverywhere, ToggleFindPanel,
};

const MAX_TABS: usize = 3;
const MAX_TAB_WIDTH: Rems = rems(14.);

type FileResults = (Entity<Buffer>, Vec<Range<Anchor>>);

pub fn add_to_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if workspace.panel::<FindPanel>(cx).is_some() {
        return;
    }
    let owner = cx.entity();
    let panel = cx.new(|cx| {
        cx.subscribe(&owner, |_, _, event, cx| {
            if matches!(event, workspace::Event::ActiveItemChanged) {
                cx.notify();
            }
        })
        .detach();
        FindPanel {
            workspace: owner.downgrade(),
            focus: cx.focus_handle(),
            toolbar_focus: cx.focus_handle(),
            tabs: Vec::new(),
            next_tab_id: 0,
            results_menu: PopoverMenuHandle::default(),
            active: 0,
            zoomed: false,
        }
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleFindPanel, window, cx| {
        workspace.toggle_panel_focus::<FindPanel>(window, cx);
    });
}

pub fn show_results(
    workspace: &mut Workspace,
    query: OpenFindInFiles,
    files: Vec<FileResults>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    add_to_workspace(workspace, window, cx);
    if let Some(panel) = workspace.focus_panel::<FindPanel>(window, cx) {
        panel.update(cx, |panel, cx| {
            let tab = Results::new(panel.next_tab_id, query, files, cx);
            if tab.files.is_empty() {
                return;
            }
            panel.results_menu.hide(cx);
            panel.next_tab_id += 1;
            panel.tabs.push(tab);
            // Pinned tabs keep unsaved buffers alive. Bound their combined footprint to
            // one project search, dropping entire old tabs rather than partial results.
            while panel.tabs.len() > 1
                && (panel.tabs.len() > MAX_TABS
                    || panel.tabs.iter().map(|tab| tab.files.len()).sum::<usize>()
                        > Search::MAX_SEARCH_RESULT_FILES
                    || panel.tabs.iter().map(|tab| tab.count).sum::<usize>()
                        > Search::MAX_SEARCH_RESULT_RANGES)
            {
                panel.tabs.remove(0);
            }
            panel.active = panel.tabs.len() - 1;
            cx.notify();
        });
    }
}

pub struct FindPanel {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    toolbar_focus: FocusHandle,
    tabs: Vec<Results>,
    next_tab_id: usize,
    results_menu: PopoverMenuHandle<ContextMenu>,
    active: usize,
    zoomed: bool,
}

struct FileGroup {
    buffer: Entity<Buffer>,
    ranges: Vec<Range<Anchor>>,
    expanded: bool,
    _subscription: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Row {
    file: usize,
    hit: Option<usize>,
}

struct Results {
    id: usize,
    query: OpenFindInFiles,
    files: Vec<FileGroup>,
    count: usize,
    rows: Vec<Row>,
    selected: usize,
    scroll: UniformListScrollHandle,
}

impl Results {
    fn new(
        id: usize,
        query: OpenFindInFiles,
        files: Vec<FileResults>,
        cx: &mut Context<FindPanel>,
    ) -> Self {
        let files: Vec<_> = files
            .into_iter()
            .filter(|(_, ranges)| !ranges.is_empty())
            .map(|(buffer, ranges)| FileGroup {
                _subscription: cx.subscribe(&buffer, |_, _, event, cx| {
                    if matches!(
                        event,
                        BufferEvent::Edited { .. } | BufferEvent::FileHandleChanged
                    ) {
                        cx.notify();
                    }
                }),
                buffer,
                ranges,
                expanded: true,
            })
            .collect();
        let count = files.iter().map(|file| file.ranges.len()).sum();
        let mut tab = Self {
            id,
            query,
            rows: Vec::with_capacity(files.len() + count),
            files,
            count,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
        };
        tab.rebuild(0);
        tab.select(1);
        tab
    }

    fn title(&self) -> String {
        self.query.query.replace(['\n', '\r'], " ")
    }

    fn actions(&self) -> [(IconName, &'static str, ResultAction); 3] {
        let fold = if self.files.iter().any(|file| file.expanded) {
            (
                IconName::FoldVertical,
                ui::t("Collapse All"),
                ResultAction::Expand(false),
            )
        } else {
            (
                IconName::ExpandVertical,
                ui::t("Expand All"),
                ResultAction::Expand(true),
            )
        };
        [
            (
                IconName::MagnifyingGlass,
                ui::t("Edit Search"),
                ResultAction::Edit,
            ),
            fold,
            (
                IconName::Eraser,
                ui::t("Clear Search Results"),
                ResultAction::Close,
            ),
        ]
    }

    fn tab_width(&self, window: &Window, cx: &App) -> Pixels {
        let rem = window.rem_size();
        let title = format!("{} {}", self.title(), self.count);
        let run = window.text_style().to_run(title.len());
        let text = window.text_system().shape_line(
            title.into(),
            TextSize::Small.rems(cx).to_pixels(rem),
            &[run],
            None,
        );
        (text.width + rems(1.25) * rem).min(MAX_TAB_WIDTH * rem)
    }

    fn rebuild(&mut self, selected_file: usize) {
        self.rows.clear();
        for (file, group) in self.files.iter().enumerate() {
            if file == selected_file {
                self.selected = self.rows.len();
            }
            self.rows.push(Row { file, hit: None });
            if group.expanded {
                self.rows.extend((0..group.ranges.len()).map(|hit| Row {
                    file,
                    hit: Some(hit),
                }));
            }
        }
        self.select(self.selected);
    }

    fn select(&mut self, index: usize) {
        self.selected = index.min(self.rows.len().saturating_sub(1));
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
    }

    fn expand(&mut self, right: bool) {
        let Some(&row) = self.rows.get(self.selected) else {
            return;
        };
        let Some(file) = self.files.get_mut(row.file) else {
            return;
        };
        if let Some(hit) = row.hit {
            if !right {
                self.select(self.selected.saturating_sub(hit + 1));
            }
        } else if file.expanded != right {
            file.expanded = right;
            self.rebuild(row.file);
        } else if right {
            self.select(self.selected + 1);
        }
    }

    fn expand_all(&mut self, expanded: bool) {
        let Some(&row) = self.rows.get(self.selected) else {
            return;
        };
        for file in &mut self.files {
            file.expanded = expanded;
        }
        self.rebuild(row.file);
    }
}

#[derive(Clone, Copy)]
enum ResultAction {
    Select,
    Edit,
    Expand(bool),
    Close,
}

fn resolve(buffer: &Buffer, anchors: &Range<Anchor>) -> Option<Range<usize>> {
    let snapshot = buffer.as_text_snapshot();
    if buffer
        .file()
        .is_some_and(|file| file.disk_state().is_deleted())
        || !anchors.start.is_valid(snapshot)
        || !anchors.end.is_valid(snapshot)
    {
        return None;
    }
    let range = anchors.start.to_offset(snapshot)..anchors.end.to_offset(snapshot);
    (range.start <= range.end).then_some(range)
}

fn snippet(snapshot: &text::BufferSnapshot, range: Range<usize>) -> (String, Range<usize>) {
    let point = snapshot.offset_to_point(range.start);
    let line_start = range.start - point.column as usize;
    let line_end = line_start + snapshot.line_len(point.row) as usize;
    let start = snapshot.clip_offset(line_start.max(range.start.saturating_sub(56)), Bias::Left);
    let end = snapshot.clip_offset(line_end.min(range.start + 240), Bias::Right);
    let mut text = snapshot
        .text_for_range(start..end)
        .collect::<String>()
        .replace('\t', " ");
    let mut highlight = range.start - start..range.end.min(end) - start;
    // Zero-width regex matches and matches starting on a line break need a visible target.
    if highlight.is_empty() {
        text.insert(highlight.start, '│');
        highlight.end += '│'.len_utf8();
    }
    (text, highlight)
}

impl FindPanel {
    fn navigate(&mut self, change: impl FnOnce(&mut Results), cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            change(tab);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn confirm(&mut self, split: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            cx.propagate();
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            cx.propagate();
            return;
        };
        let Some(&row) = tab.rows.get(tab.selected) else {
            return;
        };
        let Some(file) = tab.files.get_mut(row.file) else {
            return;
        };
        let Some(hit) = row.hit else {
            file.expanded = !file.expanded;
            tab.rebuild(row.file);
            cx.notify();
            return;
        };
        let Some(anchors) = file.ranges.get(hit).cloned() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let buffer = file.buffer.clone();
        window.defer(cx, move |window, cx| {
            let Some(range) = resolve(buffer.read(cx), &anchors) else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                let pane = split.then(|| {
                    workspace.split_pane(
                        workspace.active_pane().clone(),
                        SplitDirection::Right,
                        window,
                        cx,
                    )
                });
                let editor = workspace
                    .open_project_item::<Editor>(pane, buffer, true, true, true, false, window, cx);
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([
                                MultiBufferOffset(range.start)..MultiBufferOffset(range.end)
                            ])
                        },
                    );
                });
            });
        });
    }

    fn render_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let tab = self.tabs.get(self.active)?;
        let row = *tab.rows.get(index)?;
        let tab_id = tab.id;
        let file = tab.files.get(row.file)?;
        let buffer = file.buffer.read(cx);
        let colors = cx.theme().colors();
        let selected = index == tab.selected;
        let item = h_flex()
            .id(match row.hit {
                Some(hit) => (
                    ElementId::from(("find-panel-file", row.file)),
                    hit.to_string(),
                )
                    .into(),
                None => ElementId::from(("find-panel-file", row.file)),
            })
            .debug_selector(move || format!("find-panel-row-{index}"))
            .w_full()
            .min_w_0()
            .h_7()
            .px_2()
            .gap_1p5()
            .rounded_sm()
            .role(gpui::Role::TreeItem)
            .aria_selected(selected)
            .cursor_pointer()
            .when(selected, |item| {
                item.aria_active_descendant().bg(colors.element_selected)
            })
            .when(!selected, |item| {
                item.hover(|item| item.bg(colors.element_hover))
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if this
                        .tabs
                        .get(this.active)
                        .is_none_or(|tab| tab.id != tab_id || tab.rows.get(index) != Some(&row))
                    {
                        return;
                    }
                    window.focus(&this.focus, cx);
                    this.navigate(|tab| tab.select(index), cx);
                    this.confirm(event.modifiers().alt, window, cx);
                }),
            );

        let Some(hit) = row.hit else {
            let path = buffer
                .file()
                .map(|file| file.full_path(cx))
                .unwrap_or_else(|| ui::t("Untitled").into());
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let parent = path
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            let icon = FileIcons::get_icon(&path, cx)
                .map(Icon::from_path)
                .unwrap_or_else(|| Icon::new(IconName::File));
            let chevron = if file.expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            let path = path.to_string_lossy().into_owned();
            return Some(
                item.aria_label(path.clone())
                    .aria_expanded(file.expanded)
                    .tooltip(Tooltip::text(path))
                    .child(Icon::new(chevron).size(IconSize::Small).color(Color::Muted))
                    .child(icon.size(IconSize::Small))
                    .child(Label::new(name).truncate().weight(gpui::FontWeight::MEDIUM))
                    .child(
                        Label::new(file.ranges.len().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Accent)
                            .flex_none(),
                    )
                    .child(
                        Label::new(parent)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_start(),
                    )
                    .into_any_element(),
            );
        };

        let item = item.pl_8();
        let Some(range) = resolve(buffer, file.ranges.get(hit)?) else {
            return Some(
                item.cursor_default()
                    .child(
                        Label::new(ui::t("Files changed. Refresh the search."))
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .into_any_element(),
            );
        };
        let snapshot = buffer.as_text_snapshot();
        let point = snapshot.offset_to_point_utf16(range.start);
        let position = format!("{}:{}", point.row + 1, point.column + 1);
        let (text, highlight) = snippet(snapshot, range);
        let label = format!("{position}  {text}");
        let text = StyledText::new(text).with_highlights([(
            highlight,
            HighlightStyle {
                background_color: Some(colors.search_match_background),
                font_weight: Some(gpui::FontWeight::BOLD),
                ..Default::default()
            },
        )]);
        Some(
            item.aria_label(label)
                .child(
                    Label::new(position)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_buffer(cx)
                        .text_ui_sm(cx)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(text),
                )
                .into_any_element(),
        )
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let focus = self.focus.clone();
        cx.emit(PanelEvent::Close);
        window.defer(cx, move |window, cx| {
            if focus.contains_focused(window, cx)
                && let Some(workspace) = workspace.upgrade()
            {
                workspace.update(cx, |workspace, cx| workspace.focus_center_pane(window, cx));
            }
        });
    }

    fn render_empty(&self, window: &Window, cx: &App) -> impl IntoElement {
        let editor = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).active_item_as::<Editor>(cx))
            .map(|editor| editor.focus_handle(cx));
        let shortcut = |label: &'static str,
                        description: &'static str,
                        action: Box<dyn Action>,
                        editor_only: bool| {
            let target = editor.clone().unwrap_or_else(|| self.focus.clone());
            let disabled =
                editor_only && !window.is_action_available_in(action.as_ref(), &target, cx);
            let binding = KeyBinding::for_action_in(action.as_ref(), &target, cx)
                .style(KeyBindingStyle::Label)
                .color(Color::Muted);
            h_flex()
                .w_full()
                .gap_2()
                .child(
                    div().w(rems(8.75)).flex_none().child(
                        Button::new(label, label)
                            .tab_index(0_isize)
                            .color(Color::Accent)
                            .disabled(disabled)
                            .on_click(move |_, window, cx| {
                                if editor_only {
                                    target.focus(window, cx);
                                }
                                window.dispatch_action(action.boxed_clone(), cx);
                            }),
                    ),
                )
                .child(
                    h_flex()
                        .w(rems(5.5))
                        .flex_none()
                        .justify_end()
                        .child(binding),
                )
                .child(Label::new(description).color(Color::Muted).truncate())
        };

        v_flex()
            .id("find-panel-empty")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .min_h(relative(1.))
                    .items_center()
                    .justify_center()
                    .p_2()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(rems(34.))
                            .gap_2()
                            .child(shortcut(
                                ui::t("Search Everywhere"),
                                ui::t("Classes, files, actions and text"),
                                Box::new(SearchEverywhere),
                                false,
                            ))
                            .child(shortcut(
                                ui::t("Find in Files"),
                                ui::t("Text in the project"),
                                Box::new(FindInFiles),
                                false,
                            ))
                            .child(shortcut(
                                ui::t("Find Usages"),
                                ui::t("References to the symbol at the cursor"),
                                Box::new(FindAllReferences::default()),
                                true,
                            ))
                            .child(shortcut(
                                ui::t("Replace in Files"),
                                ui::t("Preview changes across files"),
                                Box::new(ReplaceInFiles),
                                false,
                            )),
                    ),
            )
    }

    fn result_action(
        &mut self,
        id: usize,
        action: ResultAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Queries can repeat and indices move when another search is closed or evicted.
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        match action {
            ResultAction::Select => self.active = index,
            ResultAction::Close => {
                self.tabs.remove(index);
                if index < self.active || self.active == self.tabs.len() {
                    self.active = self.active.saturating_sub(1);
                }
            }
            ResultAction::Edit | ResultAction::Expand(_) if self.active != index => return,
            ResultAction::Edit => {
                if let Some(tab) = self.tabs.get(index) {
                    window.focus(&self.focus, cx);
                    window.dispatch_action(tab.query.boxed_clone(), cx);
                }
                return;
            }
            ResultAction::Expand(expand) => self.navigate(|tab| tab.expand_all(expand), cx),
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn render_tab(
        &self,
        index: usize,
        tab: &Results,
        count_visible: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = tab.id;
        let colors = cx.theme().colors();
        let selected = index == self.active;
        let title = tab.title();
        let count = ui::t("{count} matches in {files} files")
            .replace("{count}", &tab.count.to_string())
            .replace("{files}", &tab.files.len().to_string());
        let label = format!("{title}  {count}");
        h_flex()
            .id(("find-panel-tab", id))
            .debug_selector(move || format!("find-panel-tab-{index}"))
            .role(gpui::Role::Tab)
            .tab_index(0_isize)
            .aria_selected(selected)
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
            .min_w_0()
            .max_w(MAX_TAB_WIDTH)
            .h(DynamicSpacing::Base24.rems(cx))
            .gap_1()
            .px_1p5()
            .rounded_sm()
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|tab| tab.border_color(colors.border_focused))
            .when(selected, |tab| tab.bg(colors.element_selected))
            .when(!selected, |tab| {
                tab.hover(|tab| tab.bg(colors.element_hover))
            })
            .child(Label::new(title).size(LabelSize::Small).truncate_middle())
            .when(count_visible, |tab_element| {
                tab_element.child(
                    Label::new(tab.count.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.result_action(id, ResultAction::Select, window, cx);
            }))
    }

    fn render_results_menu(
        &self,
        id: usize,
        compact: bool,
        cx: &Context<Self>,
    ) -> PopoverMenu<ContextMenu> {
        let panel = cx.weak_entity();
        let trigger = IconButton::toolbar(
            ("find-panel-tabs-menu", id),
            IconName::ChevronDown,
            ui::t("Show All Tabs"),
        )
        .aria_expanded(self.results_menu.is_deployed());
        PopoverMenu::new(("find-panel-overflow", id))
            .with_handle(self.results_menu.clone())
            .trigger(trigger)
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let owner = panel.upgrade()?;
                let state = owner.read(cx);
                let active = state.tabs.get(state.active)?;
                if active.id != id {
                    return None;
                }
                let actions = compact.then(|| active.actions());
                let handler = |target, action| {
                    let panel = panel.clone();
                    move |window: &mut Window, cx: &mut App| {
                        if let Some(owner) = panel.upgrade() {
                            owner.update(cx, |this, cx| {
                                if this.tabs.get(this.active).is_some_and(|tab| tab.id == id) {
                                    this.result_action(target, action, window, cx);
                                }
                            });
                        }
                    }
                };
                Some(ContextMenu::build(window, cx, |menu, window, cx| {
                    let state = owner.read(cx);
                    let active_index = state.active;
                    let mut menu = menu.end_slot_action(Box::new(menu::SecondaryConfirm));
                    for (index, tab) in state.tabs.iter().enumerate() {
                        let title = format!("{}. {}", index + 1, tab.title());
                        let close = format!("{} · {title}", ui::t("Close Tab"));
                        menu = menu.entry_with_end_slot(
                            title,
                            None,
                            handler(tab.id, ResultAction::Select),
                            IconName::Close,
                            close.into(),
                            handler(tab.id, ResultAction::Close),
                        );
                    }
                    if let Some(actions) = actions {
                        menu = menu.separator();
                        for (icon, label, action) in actions {
                            menu = menu.item(
                                ui::ContextMenuEntry::new(label)
                                    .icon(icon)
                                    .handler(handler(id, action)),
                            );
                        }
                    }
                    menu.select_first(&menu::SelectFirst, window, cx);
                    for _ in 0..active_index {
                        menu.select_next(&menu::SelectNext, window, cx);
                    }
                    menu
                }))
            })
    }

    fn render_results_bar(&self, width: Pixels, window: &Window, cx: &Context<Self>) -> Div {
        let bar = h_flex().size_full().gap_0p5();
        let Some(active) = self.tabs.get(self.active) else {
            return bar;
        };
        let id = active.id;
        let actions = active.actions();
        let rem = window.rem_size();
        let gap = rems(0.125) * rem;
        let slot = DynamicSpacing::Base24.rems(cx) * rem + gap;
        let buttons_width = slot * actions.len() as f32;
        // The outer header already reserved the Find title, zoom and hide controls.
        let compact = width < buttons_width + slot + rems(6.) * rem;
        let all_fit = !compact
            && self
                .tabs
                .iter()
                .map(|tab| tab.tab_width(window, cx) + gap)
                .sum::<Pixels>()
                <= width - buttons_width;
        let overflow =
            compact || (!all_fit && self.tabs.len() > 1) || self.results_menu.is_deployed();
        let tabs_width = width
            - if compact { px(0.) } else { buttons_width }
            - if overflow { slot } else { px(0.) };
        let tabs = h_flex()
            .id("find-panel-tabs")
            .role(gpui::Role::TabList)
            .aria_label(ui::t("Search Results"))
            .min_w_0()
            .flex_1()
            .gap_0p5()
            .children(
                self.tabs
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| all_fit || *index == self.active)
                    .map(|(index, tab)| {
                        self.render_tab(index, tab, tabs_width >= rems(5.) * rem, cx)
                    }),
            );
        let bar = bar.child(tabs).when(overflow, |bar| {
            bar.child(self.render_results_menu(id, compact, cx))
        });
        if compact {
            bar
        } else {
            bar.children(actions.into_iter().map(|(icon, label, action)| {
                let button_id: &'static str = icon.into();
                IconButton::toolbar((button_id, id), icon, label).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.result_action(id, action, window, cx);
                    },
                ))
            }))
        }
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        let (zoom, label) = if self.zoomed {
            (IconName::Minimize, ui::t("Restore"))
        } else {
            (IconName::Maximize, ui::t("Maximize Panel"))
        };
        ui::tool_window_header(ui::t("Find"), cx)
            .track_focus(&self.toolbar_focus)
            .child(
                Label::new(ui::t("Find"))
                    .weight(gpui::FontWeight::SEMIBOLD)
                    .flex_none(),
            )
            .child(
                container_query(move |size, window, cx| {
                    panel.update(cx, |this, cx| {
                        this.render_results_bar(size.width, window, cx)
                    })
                })
                .flex_1()
                .min_w_0(),
            )
            .child(
                IconButton::toolbar("find-panel-zoom", zoom, label).on_click(cx.listener(
                    |this, _, _, cx| {
                        cx.emit(if this.zoomed {
                            PanelEvent::ZoomOut
                        } else {
                            PanelEvent::ZoomIn
                        });
                    },
                )),
            )
            .child(
                IconButton::toolbar("find-panel-hide", IconName::Dash, ui::t("Hide Tool Window"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
    }
}

impl Render for FindPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The default keymaps bind Tab and Down to SelectNext. Keep Tab available
        // for controls without swallowing a custom binding or a popup's own keys.
        let handle = window.window_handle();
        let keys = cx.listener(move |this, event: &gpui::KeystrokeEvent, window, cx| {
            let modifiers = event.keystroke.modifiers;
            if event.keystroke.key != "tab"
                || modifiers.alt
                || modifiers.platform
                || modifiers.control
                || handle != window.window_handle()
                || window.has_pending_keystrokes()
                || !this.focus.contains_focused(window, cx)
                || this.results_menu.is_deployed()
            {
                return;
            }
            let (bindings, pending) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&event.keystroke), &event.context_stack);
            if pending
                || bindings.first().is_some_and(|binding| {
                    !binding.action().as_any().is::<menu::SelectNext>()
                        && !binding.action().as_any().is::<menu::SelectPrevious>()
                })
            {
                return;
            }
            if modifiers.shift {
                window.focus_prev(cx);
            } else {
                if this.focus.is_focused(window) {
                    window.focus(&this.toolbar_focus, cx);
                }
                window.focus_next(cx);
            }
            cx.stop_propagation();
        });
        window.use_keyed_state(("find-panel-keys", cx.entity_id()), cx, |_, cx| {
            cx.intercept_keystrokes(keys)
        });
        let panel = v_flex()
            .key_context("FindPanel")
            .track_focus(&self.focus)
            .tab_group()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| {
                this.navigate(|tab| tab.select(tab.selected.saturating_sub(1)), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| {
                this.navigate(|tab| tab.select(tab.selected + 1), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectParent, _, cx| {
                this.navigate(|tab| tab.expand(false), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectChild, _, cx| {
                this.navigate(|tab| tab.expand(true), cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.confirm(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| {
                this.confirm(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
            .child(self.render_header(cx));
        if let Some(tab) = self.tabs.get(self.active) {
            panel.child(
                uniform_list(
                    ("find-panel-results", tab.id),
                    tab.rows.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|index| this.render_row(index, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&tab.scroll)
                .min_h_0()
                .flex_1()
                .w_full(),
            )
        } else {
            panel.child(self.render_empty(window, cx))
        }
    }
}

impl EventEmitter<PanelEvent> for FindPanel {}

impl Focusable for FindPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for FindPanel {
    fn persistent_name() -> &'static str {
        "FindPanel"
    }

    fn panel_key() -> &'static str {
        Self::persistent_name()
    }

    fn activation_priority(&self) -> u32 {
        10
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(284.)
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        EditorSettings::get_global(cx)
            .search
            .button
            .then_some(IconName::MagnifyingGlass)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Find"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFindPanel)
    }

    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings.editor.search.get_or_insert_default().button = Some(false);
        }))
    }

    fn is_zoomed(&self, _: &Window, _: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
}

#[cfg(test)]
mod tests;
