use super::*;
use crate::git::DisplayDiffHunk;
use gpui::{PathBuilder, canvas};
use std::ops::Range;
use ui::{ContextMenu, PopoverMenu, Tooltip};

pub(super) struct GitGutter {
    pub(super) width: Pixels,
    number_width: Pixels,
    left_ratio: f32,
}

#[derive(Debug, PartialEq)]
struct ChangeBand {
    before: Range<usize>,
    after: Range<usize>,
}

fn change_bands(rows: impl IntoIterator<Item = (bool, bool)>) -> Vec<ChangeBand> {
    let mut bands = Vec::new();
    let mut active: Option<ChangeBand> = None;
    for (row, (before, after)) in rows.into_iter().enumerate() {
        if !before && !after {
            if let Some(band) = active.take() {
                bands.push(band);
            }
            continue;
        }
        // The editors share display rows, including padding rows inserted for
        // unequal hunks. Only real text contributes to the height on each side.
        let band = active.get_or_insert_with(|| ChangeBand {
            before: row..row,
            after: row..row,
        });
        if before {
            band.before.end = row + 1;
        }
        if after {
            band.after.end = row + 1;
        }
    }
    if let Some(band) = active {
        bands.push(band);
    }
    bands
}

impl GitGutter {
    pub(super) fn new(
        left_ratio: f32,
        style: &EditorStyle,
        left: &Entity<Editor>,
        right: &Entity<Editor>,
        window: &Window,
        cx: &App,
    ) -> Self {
        let font = style.text.font_size.to_pixels(window.rem_size());
        let number_width = if right.read(cx).line_numbers_enabled(cx) {
            let maximum = [left, right]
                .into_iter()
                .map(|editor| {
                    editor
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .snapshot(cx)
                        .widest_line_number()
                })
                .max()
                .unwrap_or(1);
            let digits = (maximum.max(1).ilog10() + 1).max(2);
            (font * (digits as f32 * 0.64 + 0.85)).ceil()
        } else {
            px(0.)
        };
        Self {
            width: number_width * 2. + px(42.),
            number_width,
            left_ratio,
        }
    }

    pub(super) fn prepaint(
        &self,
        headers: &SplitBufferHeadersElement,
        before: &EditorSnapshot,
        after: &EditorSnapshot,
        bounds: Bounds<Pixels>,
        line_height: Pixels,
        rows: Range<DisplayRow>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let origin = point(
            bounds.left() + (bounds.size.width - self.width) * self.left_ratio,
            bounds.top(),
        );
        let offset = Pixels::from(
            (f64::from(rows.start.0) - after.scroll_position().y) * f64::from(line_height),
        );
        let count = rows.end.0.saturating_sub(rows.start.0) as usize;
        let left = before.row_infos(rows.start).take(count).collect::<Vec<_>>();
        let right = after.row_infos(rows.start).take(count).collect::<Vec<_>>();
        let bands = change_bands((0..count).map(|index| {
            (
                left.get(index)
                    .is_some_and(|info| info.diff_status.is_some()),
                right
                    .get(index)
                    .is_some_and(|info| info.diff_status.is_some()),
            )
        }));
        let number_width = self.number_width;
        let colors = cx.theme().colors();
        let mut content = div()
            .id("git-comparison-gutter")
            .debug_selector(|| "git-comparison-gutter".into())
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(colors.editor_gutter_background)
            .border_x_1()
            .border_color(colors.border_variant)
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        let colors = cx.theme().colors();
                        for band in bands {
                            let color = if band.before.is_empty() {
                                colors.version_control_added.opacity(0.25)
                            } else if band.after.is_empty() {
                                colors.text_muted.opacity(0.32)
                            } else {
                                colors.version_control_modified.opacity(0.25)
                            };
                            let start = bounds.top() + offset;
                            let left_top = start + line_height * band.before.start;
                            let right_top = start + line_height * band.after.start;
                            let left_bottom =
                                (start + line_height * band.before.end).max(left_top + px(1.));
                            let right_bottom =
                                (start + line_height * band.after.end).max(right_top + px(1.));
                            let center = bounds.center().x + px(8.);
                            let mut path = PathBuilder::fill();
                            path.move_to(point(bounds.left(), left_top));
                            path.line_to(point(center - px(11.), left_top));
                            path.curve_to(
                                point(center, (left_top + right_top) / 2.),
                                point(center - px(4.), left_top),
                            );
                            path.curve_to(
                                point(center + px(11.), right_top),
                                point(center + px(4.), right_top),
                            );
                            path.line_to(point(bounds.right(), right_top));
                            path.line_to(point(bounds.right(), right_bottom));
                            path.line_to(point(center + px(11.), right_bottom));
                            path.curve_to(
                                point(center, (left_bottom + right_bottom) / 2.),
                                point(center + px(4.), right_bottom),
                            );
                            path.curve_to(
                                point(center - px(11.), left_bottom),
                                point(center - px(4.), left_bottom),
                            );
                            path.line_to(point(bounds.left(), left_bottom));
                            path.close();
                            if let Ok(path) = path.build() {
                                window.paint_path(path, color);
                            }
                        }
                    },
                )
                .absolute()
                .size_full(),
            );
        if number_width > px(0.) {
            for index in 0..count {
                let number = |row: Option<&multi_buffer::RowInfo>| {
                    div()
                        .w(number_width)
                        .text_right()
                        .pr_1()
                        .text_color(if row.is_some_and(|row| row.diff_status.is_some()) {
                            colors.text
                        } else {
                            colors.text_muted
                        })
                        .children(
                            row.and_then(|row| row.buffer_row)
                                .map(|row| (row + 1).to_string()),
                        )
                };
                let omitted = index
                    .checked_sub(1)
                    .and_then(|previous| {
                        let previous = right.get(previous)?;
                        let next = right.get(index + 1)?;
                        (previous.buffer_id == next.buffer_id
                            && right.get(index)?.buffer_row.is_none()
                            && next.buffer_row? > previous.buffer_row?.saturating_add(1))
                        .then_some(())
                    })
                    .is_some();
                content = content.child(
                    h_flex()
                        .absolute()
                        .top(offset + line_height * index)
                        .w_full()
                        .h(line_height)
                        .font(headers.style.text.font())
                        .text_size(headers.style.text.font_size)
                        .line_height(line_height)
                        .pl(px(18.))
                        .pr_1()
                        .justify_between()
                        .child(number(left.get(index)))
                        .when(omitted, |line| {
                            line.child(Label::new("…").size(LabelSize::XSmall).color(Color::Muted))
                        })
                        .child(number(right.get(index))),
                );
            }
        }
        let allow_actions = headers
            .rhs_editor
            .read(cx)
            .project()
            .is_some_and(|project| !project.read(cx).is_read_only(cx));
        let mut seen = HashSet::default();
        for (snapshot, editor) in [(after, &headers.rhs_editor), (before, &headers.lhs_editor)] {
            if !allow_actions {
                break;
            }
            let hunks = snapshot
                .display_diff_hunks_for_rows(rows.clone(), editor.read(cx).folded_buffers(cx))
                .collect::<Vec<_>>();
            for hunk in hunks {
                let DisplayDiffHunk::Unfolded {
                    display_row_range,
                    status,
                    multi_buffer_range,
                    is_created_file,
                    ..
                } = hunk
                else {
                    continue;
                };
                let row = display_row_range.start;
                if !rows.contains(&row) || !seen.insert(row) {
                    continue;
                }
                if let Some(action) = change_action(
                    editor,
                    row,
                    status,
                    multi_buffer_range,
                    is_created_file,
                    line_height,
                    window,
                    cx,
                ) {
                    content = content.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(offset + line_height * (row.0 - rows.start.0) as f32)
                            .child(action),
                    );
                }
            }
        }
        let mut content = content.into_any_element();
        SplitBufferHeadersElement::prepaint_header(
            &mut content,
            origin,
            size(
                AvailableSpace::Definite(self.width),
                AvailableSpace::Definite(bounds.size.height),
            ),
            bounds,
            window,
            cx,
        );
        content
    }
}

pub(crate) fn change_action(
    editor: &Entity<Editor>,
    row: DisplayRow,
    status: buffer_diff::DiffHunkStatus,
    multi_buffer_range: Range<Anchor>,
    is_created_file: bool,
    line_height: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let renderer = editor.read(cx).diff_hunk_renderer();
    if renderer
        .render_hunk_controls(
            row.0,
            &status,
            multi_buffer_range.clone(),
            is_created_file,
            editor,
            window,
            cx,
        )
        .is_none()
    {
        return None;
    }
    let project = editor.read(cx).project()?.downgrade();
    if project
        .read_with(cx, |project, cx| project.is_read_only(cx))
        .unwrap_or(true)
    {
        return None;
    }
    let editor = editor.downgrade();
    let title = ui::t("Change Actions");
    Some(
        div()
            .w(px(19.))
            .h(line_height)
            .flex()
            .items_center()
            .justify_center()
            .debug_selector(move || format!("git-hunk-actions-{}", row.0))
            .child(
                PopoverMenu::new(("git-change", row.0 as usize))
                    .trigger_with_tooltip(
                        IconButton::new(
                            ("git-change-actions", row.0 as usize),
                            IconName::ChevronRight,
                        )
                        .aria_label(title)
                        .size(ButtonSize::None)
                        .icon_size(IconSize::Small),
                        Tooltip::text(title),
                    )
                    .menu(move |window, cx| {
                        let editor = editor.upgrade()?;
                        let project = project.upgrade()?;
                        if project.read(cx).is_read_only(cx) {
                            return None;
                        }
                        let range = multi_buffer_range.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            menu.custom_row(move |window, cx| {
                                let renderer = editor.read(cx).diff_hunk_renderer();
                                let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
                                if project.read(cx).is_read_only(cx)
                                    || !range.start.is_valid(&snapshot)
                                    || !range.end.is_valid(&snapshot)
                                {
                                    return Label::new(ui::t("Changes updated")).into_any_element();
                                }
                                renderer
                                    .render_hunk_controls(
                                        row.0,
                                        &status,
                                        range.clone(),
                                        is_created_file,
                                        &editor,
                                        window,
                                        cx,
                                    )
                                    .unwrap_or_else(|| gpui::Empty.into_any_element())
                            })
                        }))
                    }),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_connections_exclude_padding_and_keep_empty_edges() {
        let bands = change_bands([
            (true, true),
            (false, true),
            (false, false),
            (true, false),
            (false, false),
            (false, true),
        ]);
        assert_eq!(
            bands,
            vec![
                ChangeBand {
                    before: 0..1,
                    after: 0..2
                },
                ChangeBand {
                    before: 3..4,
                    after: 3..3
                },
                ChangeBand {
                    before: 5..5,
                    after: 5..6
                },
            ]
        );
    }
}
