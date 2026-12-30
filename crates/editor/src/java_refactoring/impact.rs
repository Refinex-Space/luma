use super::*;
use gpui::{FontWeight, ScrollStrategy, UniformListScrollHandle, uniform_list};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Group(usize),
    File(usize),
    Dependent(usize),
    Test(usize),
}

enum Tests {
    Hidden,
    Pending,
    Ready(RelatedTests),
    Unavailable,
    Stale,
}

struct Group {
    name: SharedString,
    children: Vec<Row>,
    collapsed: bool,
}

pub(super) struct Impact {
    pub focus: FocusHandle,
    visible: Option<bool>,
    groups: Vec<Group>,
    tests: Tests,
    detail: Option<Row>,
    detail_scroll: ScrollHandle,
    rows: Vec<Row>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    pub modules: usize,
    pub operations: usize,
    pub warnings: Vec<SharedString>,
    warning_rows: ListState,
    pub warning_focus: FocusHandle,
    pub warnings_expanded: bool,
    pub notices: Vec<(SharedString, Color)>,
}

impl Impact {
    pub fn new(cx: &mut App) -> Self {
        Self {
            focus: cx.focus_handle(),
            visible: None,
            groups: Vec::new(),
            tests: Tests::Hidden,
            detail: None,
            detail_scroll: ScrollHandle::new(),
            rows: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            modules: 0,
            operations: 0,
            warnings: Vec::new(),
            warning_rows: ListState::new(0, ListAlignment::Top, px(48.)),
            warning_focus: cx.focus_handle(),
            warnings_expanded: false,
            notices: Vec::new(),
        }
    }

    pub fn reset(&mut self, files: &[PreviewFile], dependents: usize, warnings: &[String]) {
        self.tests = Tests::Hidden;
        self.detail = None;
        self.group_files(files, dependents);
        let mut seen = files
            .iter()
            .flat_map(|file| &file.risks)
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        self.warnings = warnings
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(ui::t(
                "Unreported Spring, XML and configuration references will not be updated.",
            )))
            .filter(|warning| seen.insert(*warning))
            .map(SharedString::new)
            .collect();
        // Warnings wrap independently at the current window width.
        self.warning_rows.reset(self.warnings.len());
        self.warnings_expanded = false;
        self.visible = None;
    }

    fn group_files(&mut self, files: &[PreviewFile], dependents: usize) {
        let mut groups = BTreeMap::<Option<&str>, Vec<Row>>::new();
        self.operations = 0;
        for (index, file) in files.iter().enumerate() {
            self.operations += usize::from(file.old_path != file.new_path);
            groups
                .entry(file.module.as_deref().filter(|name| !name.is_empty()))
                .or_default()
                .push(Row::File(index));
        }
        self.modules = groups.keys().flatten().count();
        self.groups = groups
            .into_iter()
            .map(|(module, children)| Group {
                name: module
                    .unwrap_or_else(|| ui::t("Unclassified"))
                    .to_owned()
                    .into(),
                children,
                collapsed: false,
            })
            .collect();
        if dependents > 0 {
            self.groups.push(Group {
                name: ui::t("Potentially affected modules").into(),
                children: (0..dependents).map(Row::Dependent).collect(),
                collapsed: false,
            });
        }
        self.rebuild();
        self.reveal(0);
    }

    #[cfg(any(feature = "test-support", test))]
    pub fn test_count(&self) -> Option<usize> {
        if let Tests::Ready(related) = &self.tests {
            Some(related.tests.len())
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(super) fn row_bounds(&self, index: usize) -> gpui::Bounds<Pixels> {
        let state = self.scroll.0.borrow();
        let viewport = state.base_handle.bounds();
        let item = state.last_item_size.expect("measured impact rows");
        let height = item.contents.height / self.rows.len() as f32;
        gpui::Bounds {
            origin: viewport.origin
                + state.base_handle.offset()
                + gpui::point(px(0.), height * index as f32),
            size: gpui::size(viewport.size.width, height),
        }
    }

    pub fn loading_tests(&mut self) {
        self.tests = Tests::Pending;
    }

    pub fn finish_tests(&mut self, result: Option<RelatedTests>) {
        if !matches!(self.tests, Tests::Pending) {
            return;
        }
        let Some(result) = result else {
            self.tests = Tests::Unavailable;
            return;
        };
        if !result.tests.is_empty() {
            // Append only. A late discovery result must not change a focused
            // item's index, expand the user's groups or move keyboard focus.
            self.groups.push(Group {
                name: ui::t("Related tests").into(),
                children: (0..result.tests.len()).map(Row::Test).collect(),
                collapsed: false,
            });
            self.rebuild();
        }
        self.tests = Tests::Ready(result);
    }

    pub fn expire_tests(&mut self) {
        if !matches!(self.tests, Tests::Hidden) {
            self.tests = Tests::Stale;
            self.groups
                .retain(|group| !matches!(group.children.first(), Some(Row::Test(_))));
            self.rebuild();
            self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
            if matches!(self.detail, Some(Row::Test(_))) {
                self.detail = None;
            }
        }
    }

    pub fn showing_detail(&self) -> bool {
        self.detail.is_some()
    }

    pub fn select_file(&mut self, index: usize, file: &PreviewFile) {
        self.detail = None;
        self.reveal(index);
        self.notices.clear();
        let mut seen = BTreeSet::new();
        for (messages, color) in [
            (&file.risks, Color::Warning),
            (&file.annotations, Color::Muted),
        ] {
            for message in messages {
                if seen.insert(message)
                    && !self
                        .warnings
                        .iter()
                        .any(|warning| warning.as_ref() == message.as_str())
                {
                    self.notices.push((message.clone().into(), color));
                }
            }
        }
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        for (index, group) in self.groups.iter().enumerate() {
            self.rows.push(Row::Group(index));
            if !group.collapsed {
                self.rows.extend_from_slice(&group.children);
            }
        }
    }

    fn select(&mut self, index: usize) {
        self.cursor = index;
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
    }

    fn reveal(&mut self, index: usize) {
        let item = self.detail.unwrap_or(Row::File(index));
        if let Some(group) = self
            .groups
            .iter_mut()
            .find(|group| group.collapsed && group.children.contains(&item))
        {
            group.collapsed = false;
            self.rebuild();
        }
        if let Some(index) = self.rows.iter().position(|candidate| *candidate == item) {
            self.select(index);
        }
    }

    fn toggle(&mut self, index: usize) {
        if let Some(group) = self.groups.get_mut(index) {
            group.collapsed = !group.collapsed;
            self.rebuild();
        }
    }

    pub fn shown(&self, window: &Window) -> bool {
        self.visible
            .unwrap_or_else(|| !compact(window) || self.focus.is_focused(window))
    }
}

pub(super) fn compact(window: &Window) -> bool {
    dialog_width(window, true) < rems(51.).to_pixels(window.rem_size())
}

pub(super) fn short(window: &Window) -> bool {
    window.viewport_size().height * 0.76 < rems(27.).to_pixels(window.rem_size())
}

fn small(label: impl Into<SharedString>) -> Label {
    Label::new(label).size(LabelSize::Small)
}

fn file_item(file: &PreviewFile, selected: bool, cx: &App) -> (String, Div) {
    let (operation, color, description) = file_description(file);
    let path = file
        .new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or_default();
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let icon = match (&file.old_path, &file.new_path) {
        (Some(_), None) => IconName::Trash,
        (None, Some(_)) => IconName::FileAdd,
        (Some(old), Some(new)) if old != new => IconName::ArrowRight,
        _ => IconName::Pencil,
    };
    let location = file
        .first_changed_line
        .map(|line| format!(":{line}"))
        .unwrap_or_default();
    let mut label = format!("{operation} · {description}{location}");
    if let Some(risk) = file.risks.first() {
        label.push_str(&format!(" · {risk}"));
    }
    let row = h_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .pl_4()
        .child(Icon::new(icon).size(IconSize::Small).color(color))
        .child(
            div().min_w_0().flex_1().child(
                small(name.to_owned())
                    .truncate_middle()
                    .when(selected, |name| name.weight(FontWeight::MEDIUM)),
            ),
        )
        .when(file.test_source == Some(true), |row| {
            row.child(small(ui::t("Test")).color(Color::Muted))
        })
        .when(!file.risks.is_empty(), |row| {
            row.child(
                Icon::new(IconName::Warning)
                    .size(IconSize::Small)
                    .color(Color::Warning),
            )
        })
        .when(!location.is_empty(), |row| {
            row.child(small(location).color(Color::Muted).buffer_font(cx))
        });
    (label, row)
}

impl Refactoring {
    pub(super) fn show_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if compact(window) {
            self.impact.visible = None;
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let show = !self.impact.shown(window);
        self.impact.visible = Some(show);
        if show {
            self.impact.focus.focus(window, cx);
            self.impact.reveal(self.cursor);
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn select_impact(&mut self, row: Row, cx: &mut Context<Self>) {
        match row {
            Row::File(file) => self.change_file(file as isize - self.cursor as isize, cx),
            Row::Dependent(_) | Row::Test(_) => {
                self.impact.detail = Some(row);
                self.impact.detail_scroll.set_offset(Default::default());
            }
            Row::Group(_) => {}
        }
    }

    fn activate_impact(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(row) = self.impact.rows.get(index).copied() else {
            return;
        };
        self.impact.select(index);
        if let Row::Group(group) = row {
            self.impact.focus.focus(window, cx);
            self.impact.toggle(group);
            cx.notify();
        } else {
            self.select_impact(row, cx);
            self.show_diff(window, cx);
        }
    }

    pub(super) fn confirm_impact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_impact(self.impact.cursor, window, cx);
    }

    pub(super) fn impact_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tree_focused = self.impact.focus.is_focused(window);
        if key == "tab" && (self.focus.is_focused(window) || tree_focused) {
            if tree_focused {
                self.show_diff(window, cx);
            } else {
                self.impact.visible = Some(true);
                self.impact.focus.focus(window, cx);
                self.impact.reveal(self.cursor);
            }
            return true;
        }
        if !tree_focused {
            if self.impact.showing_detail() && self.focus.is_focused(window) {
                let scroll = &self.impact.detail_scroll;
                let mut offset = scroll.offset();
                let page = scroll.bounds().size.height.max(px(30.));
                match key {
                    "up" => offset.y += px(22.),
                    "down" => offset.y -= px(22.),
                    "home" => offset.y = px(0.),
                    "end" => offset.y = -scroll.max_offset().y,
                    "pageup" => offset.y += page,
                    "pagedown" => offset.y -= page,
                    _ => return false,
                }
                scroll.set_offset(offset);
                return true;
            }
            return false;
        }
        let last = self.impact.rows.len().saturating_sub(1);
        let next = match key {
            "up" => self.impact.cursor.saturating_sub(1),
            "down" => (self.impact.cursor + 1).min(last),
            "home" => 0,
            "end" => last,
            "left" | "right" => {
                if let Some(Row::Group(id)) = self.impact.rows.get(self.impact.cursor).copied() {
                    if let Some(group) = self.impact.groups.get(id)
                        && group.collapsed == (key == "right")
                    {
                        self.impact.toggle(id);
                    } else if key == "right" {
                        self.impact.select((self.impact.cursor + 1).min(last));
                    }
                } else if key == "left" {
                    if let Some(parent) = self
                        .impact
                        .rows
                        .iter()
                        .take(self.impact.cursor)
                        .rposition(|row| matches!(row, Row::Group(_)))
                    {
                        self.impact.select(parent);
                    }
                } else {
                    self.confirm_impact(window, cx);
                }
                return true;
            }
            "space" | "enter" => {
                self.confirm_impact(window, cx);
                return true;
            }
            _ => return false,
        };
        self.impact.select(next);
        if !compact(window)
            && let Some(row) = self.impact.rows.get(next).copied()
        {
            self.select_impact(row, cx);
        }
        true
    }

    fn impact_row(&self, index: usize, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let Some(Step::Preview(preview)) = &self.step else {
            return None;
        };
        let row = *self.impact.rows.get(index)?;
        let focused = self.impact.focus.is_focused(window);
        let selected = if focused {
            index == self.impact.cursor
        } else {
            row == self.impact.detail.unwrap_or(Row::File(self.cursor))
        };
        let colors = cx.theme().colors();
        let item = h_flex()
            .id(("java-impact", index))
            .debug_selector(move || format!("java-impact-row-{index}"))
            .role(Role::TreeItem)
            .aria_selected(selected)
            .w_full()
            .min_w_0()
            .h_7()
            .px_2()
            .gap_1()
            .when(selected, |item| {
                item.bg(colors.element_selected)
                    .when(focused, |item| item.aria_active_descendant())
            })
            .when(!self.saving, |item| {
                item.cursor_pointer()
                    .when(!selected, |item| {
                        item.hover(|style| style.bg(colors.element_hover))
                    })
                    .on_click(cx.listener(move |dialog, _, window, cx| {
                        if dialog.impact.rows.get(index) == Some(&row) {
                            dialog.activate_impact(index, window, cx);
                        }
                    }))
            });
        let item = match row {
            Row::Group(group) => {
                let group = self.impact.groups.get(group)?;
                let count = group.children.len().to_string();
                item.aria_expanded(!group.collapsed)
                    .aria_label(format!("{}  {count}", group.name))
                    .child(
                        Icon::new(if group.collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(match group.children.first() {
                            Some(Row::Dependent(_)) => IconName::GitBranch,
                            Some(Row::Test(_)) => IconName::TestSymbol,
                            _ => IconName::Box,
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        small(group.name.clone())
                            .weight(FontWeight::SEMIBOLD)
                            .truncate(),
                    )
                    .child(small(count).color(Color::Muted).flex_none())
            }
            Row::File(file) => {
                let (label, content) = file_item(preview.files.get(file)?, selected, cx);
                item.aria_label(label.clone())
                    .tooltip(Tooltip::text(label))
                    .child(content)
            }
            Row::Test(index) => {
                let Tests::Ready(tests) = &self.impact.tests else {
                    return None;
                };
                let test = tests.tests.get(index)?;
                let short = test.class.rsplit('.').next().unwrap_or(&test.class);
                let label = format!("{short}.{}", test.method);
                let status = if test.discovered {
                    ui::t("Discovered")
                } else {
                    ui::t("Not verified")
                };
                let title = format!(
                    "{} · {}.{} · {status}",
                    test.module, test.class, test.method
                );
                item.aria_label(title.clone())
                    .tooltip(Tooltip::text(title))
                    .pl_7()
                    .child(Icon::new(IconName::TestSymbol).size(IconSize::Small).color(
                        if test.discovered {
                            Color::Accent
                        } else {
                            Color::Muted
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(small(label).truncate_middle()),
                    )
                    .when(!test.discovered, |row| {
                        row.child(
                            Icon::new(IconName::CircleHelp)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
            }
            Row::Dependent(index) => {
                let module = preview.affected_modules.get(index)?.clone();
                item.aria_label(module.clone())
                    .tooltip(Tooltip::text(module.clone()))
                    .pl_7()
                    .child(
                        Icon::new(IconName::Box)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(small(module).color(Color::Muted).truncate())
            }
        };
        Some(item.into_any_element())
    }

    pub(super) fn test_indicator(&self, compact: bool, cx: &Context<Self>) -> Option<AnyElement> {
        let (amount, tooltip, enabled) = match &self.impact.tests {
            Tests::Hidden => return None,
            Tests::Pending => (
                "…".to_string(),
                ui::t("Finding related tests…").to_owned(),
                false,
            ),
            Tests::Stale => (
                "–".to_string(),
                ui::t("This preview has expired").to_owned(),
                false,
            ),
            Tests::Unavailable => (
                "?".to_string(),
                ui::t("Related tests could not be verified.").to_owned(),
                false,
            ),
            Tests::Ready(related) => {
                let total = related.tests.len();
                let suffix = if related.partial { "+" } else { "" };
                let label = if related.partial && related.tests.iter().all(|test| test.discovered) {
                    ui::t("The test search may be incomplete.")
                } else if related.partial {
                    ui::t("Some related tests could not be verified.")
                } else if total == 0 {
                    ui::t("No related tests found")
                } else {
                    ui::t("Show related tests")
                };
                (
                    if total == 0 && related.partial {
                        "?".to_owned()
                    } else {
                        format!("{total}{suffix}")
                    },
                    label.to_owned(),
                    total > 0,
                )
            }
        };
        let label = if compact {
            amount.clone()
        } else {
            format!("{}  {amount}", ui::t("Related tests"))
        };
        Some(
            Button::new("java-related-tests", label)
                .start_icon(Icon::new(IconName::TestSymbol).size(IconSize::Small))
                .aria_label(format!("{tooltip} · {amount}"))
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(tooltip))
                .disabled(!enabled || self.saving)
                .when(enabled, |button| button.tab_index(0_isize))
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.saving {
                        return;
                    }
                    let Some(group) = this
                        .impact
                        .groups
                        .iter_mut()
                        .find(|group| matches!(group.children.first(), Some(Row::Test(_))))
                    else {
                        return;
                    };
                    group.collapsed = false;
                    this.impact.rebuild();
                    if let Some(index) = this
                        .impact
                        .rows
                        .iter()
                        .position(|row| matches!(row, Row::Test(_)))
                    {
                        this.impact.visible = Some(true);
                        this.impact.focus.focus(window, cx);
                        this.impact.select(index);
                        if !self::compact(window) {
                            this.select_impact(Row::Test(0), cx);
                        }
                        cx.notify();
                    }
                }))
                .into_any_element(),
        )
    }

    pub(super) fn impact_detail(
        &self,
        preview: &JavaPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll = &self.impact.detail_scroll;
        let mut content = v_flex().w_full().min_w_0().gap_2().p_3();
        let (label, icon) = match self.impact.detail? {
            Row::Test(index) => {
                let Tests::Ready(related) = &self.impact.tests else {
                    return None;
                };
                let test = related.tests.get(index)?;
                let status = if test.discovered {
                    ui::t("Discovered")
                } else {
                    ui::t("Not verified")
                };
                let relation = if test.depth == 1 {
                    ui::t("Direct call")
                } else {
                    ui::t("Indirect call")
                };
                content = content
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::TestSymbol)
                                    .size(IconSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(small(test.module.clone()).truncate_middle())
                            .child(div().flex_1())
                            .child(small(status).color(if test.discovered {
                                Color::Accent
                            } else {
                                Color::Warning
                            })),
                    )
                    .child(div().w_full().whitespace_normal().child(
                        Label::new(format!("{}.{}", test.class, test.method)).buffer_font(cx),
                    ))
                    .child(
                        div()
                            .id("java-related-path")
                            .w_full()
                            .tooltip(Tooltip::text(test.path.clone()))
                            .child(
                                small(format!("{}:{}", test.path, test.line))
                                    .truncate_middle()
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .pt_2()
                            .child(small(relation).weight(FontWeight::SEMIBOLD)),
                    )
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .child(small(test.call_path.clone()).buffer_font(cx)),
                    )
                    .child(
                        small(ui::t("Static call path. The test has not been run."))
                            .color(Color::Muted),
                    );
                if let Some(file) = test.change {
                    content = content.child(
                        h_flex().child(
                            Button::new("java-related-change", ui::t("Show test changes"))
                                .start_icon(Icon::new(IconName::DiffUnified).size(IconSize::Small))
                                .tab_index(0_isize)
                                .disabled(self.saving)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.change_file(file as isize - this.cursor as isize, cx);
                                    this.show_diff(window, cx);
                                })),
                        ),
                    );
                } else {
                    content = content.child(
                        small(ui::t("This test file will not be modified.")).color(Color::Muted),
                    );
                }
                (ui::t("Related test"), IconName::TestSymbol)
            }
            Row::Dependent(index) => {
                let module = preview.affected_modules.get(index)?.clone();
                content=content.child(Label::new(module).weight(FontWeight::MEDIUM))
                    .child(div().whitespace_normal().child(small(ui::t("This module depends on a changed module. Check its callers and tests.")).color(Color::Muted)));
                (ui::t("Potentially affected modules"), IconName::GitBranch)
            }
            _ => return None,
        };
        let file = self.cursor;
        Some(
            v_flex()
                .h_full()
                .min_h_0()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .debug_selector(|| "java-impact-detail".into())
                .child(
                    h_flex()
                        .px_2()
                        .h_8()
                        .w_full()
                        .flex_none()
                        .gap_1p5()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                        .child(small(label).weight(FontWeight::SEMIBOLD))
                        .child(div().flex_1())
                        .child(
                            Button::new("return-to-diff", ui::t("Back to changes"))
                                .label_size(LabelSize::Small)
                                .tab_index(0_isize)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.change_file(file as isize - this.cursor as isize, cx);
                                    this.show_diff(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .overflow_hidden()
                        .child(
                            div()
                                .id("java-impact-detail-scroll")
                                .size_full()
                                .overflow_y_scroll()
                                .track_scroll(scroll)
                                .child(content),
                        )
                        .vertical_scrollbar_for(scroll, window, cx),
                )
                .into_any_element(),
        )
    }

    pub(super) fn has_warning_toggle(&self, window: &Window) -> bool {
        matches!(self.step, Some(Step::Preview(_)))
            && self.invalid.is_none()
            && self.error.is_none()
            && !self.impact.warnings.is_empty()
            && short(window)
    }

    pub(super) fn toggle_warnings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.impact.warnings_expanded = !self.impact.warnings_expanded;
        self.impact.warning_focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn warning_key(
        &mut self,
        key: &str,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.impact.warning_focus.is_focused(window) {
            match key {
                "tab" => self.focus.focus(window, cx),
                "space" | "enter" => self.toggle_warnings(window, cx),
                "up" if self.impact.warnings_expanded => {
                    self.impact.warning_rows.scroll_by(px(-22.))
                }
                "down" if self.impact.warnings_expanded => {
                    self.impact.warning_rows.scroll_by(px(22.))
                }
                _ => return false,
            }
        } else if key == "tab" && shift && self.focus.is_focused(window) {
            self.impact.warning_focus.focus(window, cx);
        } else {
            return false;
        }
        cx.notify();
        true
    }

    pub(super) fn warning_summary(
        &self,
        undo: bool,
        consequence: &'static str,
        cx: &Context<Self>,
    ) -> Div {
        let expanded = self.impact.warnings_expanded;
        let label = format!(
            "{}  {}",
            ui::t("Review warnings"),
            self.impact.warnings.len()
        );
        h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .child(
                Button::new("java-warning-toggle", label.clone())
                    .track_focus(&self.impact.warning_focus)
                    .tab_index(0_isize)
                    .aria_expanded(expanded)
                    .tooltip(Tooltip::text(format!("{label}  ·  Shift+Tab")))
                    .label_size(LabelSize::Small)
                    .color(Color::Warning)
                    .start_icon(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .end_icon(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronUp
                        })
                        .size(IconSize::XSmall),
                    )
                    .disabled(self.saving)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_warnings(window, cx))),
            )
            .child(
                div()
                    .id("refactoring-save-consequence")
                    .flex_1()
                    .min_w_0()
                    .aria_label(consequence)
                    .tooltip(Tooltip::text(consequence))
                    .child(
                        small(if undo {
                            ui::t("Undo and save all files")
                        } else {
                            ui::t("Save all files. Undo together.")
                        })
                        .color(Color::Muted)
                        .truncate(),
                    ),
            )
    }

    pub(super) fn impact_warnings(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let warning_height = if compact(window) { 3.25 } else { 1.6 };
        let height = rems((warning_height * self.impact.warnings.len() as f32).min(7.));
        let warnings = list(
            self.impact.warning_rows.clone(),
            cx.processor(|dialog, index: usize, _, _| {
                dialog
                    .impact
                    .warnings
                    .get(index)
                    .map(|warning| {
                        notice(("refactoring-risk", index), warning.clone(), Color::Warning)
                    })
                    .unwrap_or_else(div)
                    .into_any_element()
            }),
        );
        div()
            .id("java-refactoring-warnings")
            .debug_selector(|| "java-refactoring-warnings".into())
            .role(Role::Group)
            .aria_label(ui::t("Review warnings"))
            .w_full()
            .min_w_0()
            .flex_none()
            .h(height)
            .max_h(window.viewport_size().height * 0.18)
            .overflow_hidden()
            .child(warnings.size_full())
            .vertical_scrollbar_for(&self.impact.warning_rows, window, cx)
            .into_any_element()
    }

    pub(super) fn impact_tree(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .id("java-impact-tree")
            .debug_selector(|| "java-impact-tree".into())
            .role(Role::Tree)
            .aria_label(ui::t("Refactoring impact"))
            .track_focus(&self.impact.focus)
            .h_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .when(compact(window), |tree| tree.w_full())
            .when(!compact(window), |tree| {
                tree.w(relative(0.31))
                    .flex_none()
                    .border_r_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(
                h_flex()
                    .w_full()
                    .h_8()
                    .flex_none()
                    .px_2()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(small(ui::t("Refactoring impact")).weight(FontWeight::SEMIBOLD)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "java-impact-rows",
                            self.impact.rows.len(),
                            cx.processor(|this, range: Range<usize>, window, cx| {
                                range
                                    .filter_map(|index| this.impact_row(index, window, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.impact.scroll)
                        .size_full(),
                    )
                    .vertical_scrollbar_for(&self.impact.scroll, window, cx),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(module: Option<&str>, file: &str) -> PreviewFile {
        PreviewFile {
            old_path: Some(file.into()),
            new_path: Some(file.into()),
            module: module.map(str::to_owned),
            diff: "@@ -1 +1 @@\n-old\n+new\n".into(),
            edit_count: 1,
            annotations: Vec::new(),
            risks: Vec::new(),
            test_source: None,
            first_changed_line: Some(1),
        }
    }

    #[gpui::test]
    fn java_refactoring_impact_groups_keep_original_edit_indices(cx: &mut App) {
        let mut impact = Impact::new(cx);
        let mut files = vec![
            change(Some("shop"), "shop/Order.java"),
            change(Some("policy"), "policy/Order.java"),
            change(Some("shop"), "shop/OrderTest.java"),
            change(None, "Other.java"),
        ];
        let move_target = files.first_mut().expect("renamed file");
        move_target.new_path = Some("shop/Cart.java".into());
        move_target.risks = vec!["binding".into(), "binding".into()];
        move_target.annotations = vec!["binding".into(), "review".into()];
        impact.reset(
            &files,
            2,
            &["global".into(), "global".into(), "binding".into()],
        );
        assert_eq!(impact.operations, 1);
        assert_eq!(impact.modules, 2);
        assert_eq!(
            impact
                .warnings
                .iter()
                .filter(|warning| warning.as_ref() == "global")
                .count(),
            1
        );
        assert!(
            !impact
                .warnings
                .iter()
                .any(|warning| warning.as_ref() == "binding")
        );
        assert_eq!(impact.rows.get(impact.cursor), Some(&Row::File(0)));
        assert_eq!(impact.rows.last(), Some(&Row::Dependent(1)));
        let group = impact
            .groups
            .iter()
            .position(|group| group.name.as_ref() == "shop")
            .expect("shop");
        impact.toggle(group);
        assert!(!impact.rows.contains(&Row::File(0)));
        assert!(impact.rows.contains(&Row::File(1)));
        impact.select_file(0, files.first().expect("renamed file"));
        assert_eq!(impact.notices.len(), 2);
        assert_eq!(
            impact.notices.first().map(|entry| entry.1),
            Some(Color::Warning)
        );
        assert_eq!(impact.rows.get(impact.cursor), Some(&Row::File(0)));
        impact.select_file(1, files.get(1).expect("other module"));
        assert!(impact.notices.is_empty());
        assert_eq!(impact.rows.get(impact.cursor), Some(&Row::File(1)));
    }
    #[gpui::test]
    fn java_refactoring_discovery_never_moves_the_review_or_revives_after_expiration(cx: &mut App) {
        let mut impact = Impact::new(cx);
        let files = [
            change(Some("core"), "core/Order.java"),
            change(Some("app"), "app/App.java"),
        ];
        impact.reset(&files, 1, &[]);
        impact.select_file(1, files.get(1).expect("selected source"));
        let cursor = impact.cursor;
        let found = || RelatedTests {
            partial: true,
            tests: ["service", "client"]
                .map(|module| project::java_refactoring::RelatedTest {
                    module: module.into(),
                    class: format!("sample.{module}.OrderTest"),
                    method: "contextLoads".into(),
                    path: format!("{module}/OrderTest.java"),
                    line: 88,
                    call_path: "contextLoads → message".into(),
                    depth: 1,
                    discovered: module == "service",
                    change: None,
                })
                .to_vec(),
        };
        impact.loading_tests();
        impact.finish_tests(Some(found()));
        assert_eq!(impact.test_count(), Some(2));
        assert_eq!(impact.cursor, cursor);
        assert_eq!(impact.rows.get(cursor), Some(&Row::File(1)));
        assert_eq!(impact.rows.last(), Some(&Row::Test(1)));
        assert_eq!(impact.modules, 2);
        assert_eq!(impact.operations, 0);
        impact.detail = Some(Row::Test(1));
        impact.expire_tests();
        impact.finish_tests(Some(found()));
        assert!(!impact.showing_detail());
        assert!(impact.test_count().is_none());
        assert!(!impact.rows.iter().any(|row| matches!(row, Row::Test(_))));
    }
}
