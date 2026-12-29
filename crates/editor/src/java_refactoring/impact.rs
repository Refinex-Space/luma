use super::*;
use gpui::{FontWeight, ScrollStrategy, UniformListScrollHandle, uniform_list};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Group(usize),
    File(usize),
    Dependent(usize),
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
    rows: Vec<Row>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    pub modules: usize,
    pub operations: usize,
    pub warnings: Vec<SharedString>,
    warning_rows: ListState,
    pub notices: Vec<(SharedString, Color)>,
}

impl Impact {
    pub fn new(cx: &mut App) -> Self {
        Self {
            focus: cx.focus_handle(),
            visible: None,
            groups: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            modules: 0,
            operations: 0,
            warnings: Vec::new(),
            warning_rows: ListState::new(0, ListAlignment::Top, px(48.)),
            notices: Vec::new(),
        }
    }

    pub fn reset(&mut self, files: &[PreviewFile], dependents: usize, warnings: &[String]) {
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

    pub fn select_file(&mut self, index: usize, file: &PreviewFile) {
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
        let item = Row::File(index);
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

    fn activate_impact(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(row) = self.impact.rows.get(index).copied() else {
            return;
        };
        self.impact.select(index);
        match row {
            Row::File(file) => {
                self.change_file(file as isize - self.cursor as isize, cx);
                self.show_diff(window, cx);
            }
            Row::Group(group) => {
                self.impact.focus.focus(window, cx);
                self.impact.toggle(group);
                cx.notify();
            }
            Row::Dependent(_) => {
                self.impact.focus.focus(window, cx);
                cx.notify();
            }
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
            return false;
        }
        let last = self.impact.rows.len().saturating_sub(1);
        let next = match key {
            "up" => self.impact.cursor.saturating_sub(1),
            "down" => (self.impact.cursor + 1).min(last),
            "home" => 0,
            "end" => last,
            "left" | "right" => {
                self.change_file(if key == "left" { -1 } else { 1 }, cx);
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
            && let Some(Row::File(file)) = self.impact.rows.get(next)
        {
            self.change_file(*file as isize - self.cursor as isize, cx);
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
            row == Row::File(self.cursor)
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
                item.aria_active_descendant().bg(colors.element_selected)
            })
            .when(!self.saving && !matches!(row, Row::Dependent(_)), |item| {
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
                        Icon::new(
                            if matches!(group.children.first(), Some(Row::Dependent(_))) {
                                IconName::GitBranch
                            } else {
                                IconName::Box
                            },
                        )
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
            .role(Role::Alert)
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
}
