use super::*;
use gpui::{DragMoveEvent, EntityId};
use ui::{ContextMenu, IconPosition, PopoverMenu};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Column {
    Name,
    Kind,
    Size,
    Modified,
    Mode,
    Owner,
}

impl Column {
    pub(super) const DATA: [Self; 5] = [
        Self::Kind,
        Self::Size,
        Self::Modified,
        Self::Mode,
        Self::Owner,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Name => t("Name"),
            Self::Kind => t("Type"),
            Self::Size => t("Size"),
            Self::Modified => t("Modified"),
            Self::Mode => t("Permissions"),
            Self::Owner => t("Owner"),
        }
    }

    pub(super) fn value(self, entry: &Entry) -> String {
        match self {
            Self::Name => basename(&entry.path),
            Self::Kind => view::kind(entry).into(),
            Self::Size if entry.kind == Kind::File => view::size(entry.size),
            Self::Size => "—".into(),
            Self::Modified => view::modified(entry),
            Self::Mode => entry
                .mode
                .map(|mode| format!("{mode:04o}"))
                .unwrap_or_else(|| "—".into()),
            Self::Owner => match (entry.uid, entry.gid) {
                (Some(user), Some(group)) => format!("{user}:{group}"),
                (Some(user), None) => user.to_string(),
                _ => "—".into(),
            },
        }
    }

    fn default_width(self) -> Pixels {
        px(match self {
            Self::Name => 0.,
            Self::Kind => 80.,
            Self::Size => 72.,
            Self::Modified => 128.,
            Self::Mode => 88.,
            Self::Owner => 92.,
        })
    }
}

#[derive(Default)]
pub(super) struct Columns {
    widths: std::collections::HashMap<usize, Pixels>,
    choices: std::collections::HashMap<usize, bool>,
}

impl Columns {
    pub(super) fn width(&self, column: Column) -> Pixels {
        self.widths
            .get(&(column as usize))
            .copied()
            .unwrap_or_else(|| column.default_width())
    }

    pub(super) fn visible(&self, available: Pixels) -> Vec<Column> {
        let mut budget = available - px(184.);
        let mut columns = Vec::with_capacity(5);
        for explicit in [true, false] {
            for column in [
                Column::Size,
                Column::Modified,
                Column::Mode,
                Column::Kind,
                Column::Owner,
            ] {
                let choice = self.choices.get(&(column as usize)).copied();
                if choice == Some(false) || choice.is_some() != explicit {
                    continue;
                }
                let width = self.width(column) + px(4.);
                if width <= budget {
                    columns.push(column);
                    budget -= width;
                }
            }
        }
        columns.sort_unstable_by_key(|column| *column as usize);
        columns
    }
}

struct ResizeColumn {
    view: EntityId,
    side: Side,
    column: Column,
    initial_x: std::cell::Cell<Pixels>,
    width: Pixels,
}

struct ResizePanes(EntityId);

impl FileBrowser {
    pub(super) fn visual_order(&self) -> [Side; 2] {
        if self.swapped {
            [Side::Right, Side::Left]
        } else {
            Side::ALL
        }
    }

    pub(super) fn compact(&self) -> bool {
        self.single || self.layout == Layout::Narrow
    }

    fn fraction(&self) -> f32 {
        let minimum = (px(330.) / self.width.max(px(660.))).min(0.5);
        self.split.clamp(minimum, 1. - minimum)
    }

    pub(super) fn pane_width(&self, side: Side) -> Pixels {
        if self.compact() {
            self.width
        } else {
            let left = self.fraction();
            let fraction = if side == self.visual_order()[0] {
                left
            } else {
                1. - left
            };
            (self.width - px(5.)) * fraction
        }
    }

    fn menu_columns(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let visible = self.pane(side).columns.visible(self.pane_width(side));
        PopoverMenu::new(("file-columns", side.key()))
            .trigger_with_tooltip(
                view::tool(side, "columns", IconName::Table, t("Columns")),
                Tooltip::text(t("Columns")),
            )
            .menu(move |window, cx| {
                let view = view.clone();
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for column in Column::DATA {
                        let view = view.clone();
                        let shown = visible.contains(&column);
                        menu = menu.toggleable_entry(
                            column.title(),
                            shown,
                            IconPosition::Start,
                            None,
                            move |_, cx| {
                                view.update(cx, |this, cx| {
                                    let columns = &mut this.pane_mut(side).columns;
                                    columns.choices.insert(column as usize, !shown);
                                    cx.notify();
                                })
                                .log_err();
                            },
                        );
                    }
                    menu.separator()
                        .entry(t("Reset columns"), None, move |_, cx| {
                            view.update(cx, |this, cx| {
                                this.pane_mut(side).columns = Columns::default();
                                cx.notify();
                            })
                            .log_err();
                        })
                }))
            })
    }

    pub(super) fn headings(&self, side: Side, cx: &Context<Self>) -> Vec<AnyElement> {
        let pane = self.pane(side);
        let visible = pane.columns.visible(self.pane_width(side));
        let mut headers = Vec::new();
        for column in std::iter::once(Column::Name).chain(visible) {
            let (current, descending) = pane.listing.sort.unwrap_or((Column::Name, false));
            let width = pane.columns.width(column);
            let mut heading = h_flex()
                .id(("sort", column as usize))
                .relative()
                .gap_0p5()
                .h_full()
                .cursor_pointer()
                .when_else(
                    column == Column::Name,
                    |row| row.flex_1().min_w_0(),
                    |row| row.w(width).flex_none().justify_end(),
                )
                .child(view::caption(column.title()))
                .when(current == column, |row| {
                    row.child(
                        Icon::new(if descending {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronUp
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let listing = &mut this.pane_mut(side).listing;
                    listing.sort = Some((column, current == column && !descending));
                    listing.sort_rows();
                    cx.notify();
                }));
            if column != Column::Name {
                heading = heading.child(
                    div()
                        .id(("resize-column", column as usize))
                        .absolute()
                        .left(px(-4.))
                        .w(px(7.))
                        .h_full()
                        .cursor_col_resize()
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .child(
                            div()
                                .ml(px(3.))
                                .w(px(1.))
                                .h_full()
                                .bg(cx.theme().colors().border_variant),
                        )
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            if event.click_count() >= 2 {
                                this.pane_mut(side)
                                    .columns
                                    .widths
                                    .remove(&(column as usize));
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }))
                        .on_drag(
                            ResizeColumn {
                                view: cx.entity_id(),
                                side,
                                column,
                                initial_x: Default::default(),
                                width,
                            },
                            |drag, _, window, cx| {
                                drag.initial_x.set(window.mouse_position().x);
                                cx.new(|_| gpui::Empty)
                            },
                        ),
                );
            }
            headers.push(heading.into_any_element());
        }
        headers.push(self.menu_columns(side, cx).into_any_element());
        headers
    }

    pub(super) fn panes(&self, cx: &Context<Self>) -> impl IntoElement {
        let [left, right] = self.visual_order();
        let compact = self.compact();
        let colors = cx.theme().colors();
        h_flex()
            .id("file-panes")
            .flex_1()
            .min_h_0()
            .w_full()
            .on_drag_move::<ResizePanes>(cx.listener(
                |this, event: &DragMoveEvent<ResizePanes>, _, cx| {
                    if event.drag(cx).0 == cx.entity_id()
                        && !this.compact()
                        && event.bounds.size.width > px(0.)
                    {
                        this.split = (event.event.position.x - event.bounds.left())
                            / event.bounds.size.width;
                        this.split = this.fraction();
                        cx.notify();
                    }
                },
            ))
            .on_drag_move::<ResizeColumn>(cx.listener(
                |this, event: &DragMoveEvent<ResizeColumn>, _, cx| {
                    let drag = event.drag(cx);
                    if drag.view == cx.entity_id() {
                        let columns = &mut this.pane_mut(drag.side).columns;
                        let width = drag.width + drag.initial_x.get() - event.event.position.x;
                        columns
                            .widths
                            .insert(drag.column as usize, width.clamp(px(48.), px(260.)));
                        cx.notify();
                    }
                },
            ))
            .child(self.pane_view(if compact { self.active } else { left }, cx))
            .when(!compact, |row| {
                row.child(
                    div()
                        .id("file-pane-divider")
                        .w(px(5.))
                        .h_full()
                        .flex_none()
                        .cursor_col_resize()
                        .bg(colors.panel_background)
                        .hover(|style| style.bg(colors.border_focused))
                        .child(div().ml(px(2.)).w(px(1.)).h_full().bg(colors.border))
                        .on_drag(ResizePanes(cx.entity_id()), |_, _, _, cx| {
                            cx.new(|_| gpui::Empty)
                        })
                        .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                            if event.click_count() >= 2 {
                                this.split = 0.5;
                                cx.notify();
                            }
                        })),
                )
                .child(self.pane_view(right, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_budget_preserves_names_and_user_choices_while_resizing() {
        let mut columns = Columns::default();
        assert_eq!(columns.visible(px(340.)).len(), 1);
        assert_eq!(columns.visible(px(780.)).len(), 5);
        columns.choices.insert(Column::Owner as usize, true);
        columns.choices.insert(Column::Size as usize, false);
        assert!(columns.visible(px(340.)) == [Column::Owner]);
        columns.widths.insert(Column::Owner as usize, px(198.));
        assert!(columns.visible(px(780.)).contains(&Column::Owner));
        assert!(!columns.visible(px(780.)).contains(&Column::Size));
        assert!(columns.visible(px(140.)).is_empty());
    }
}
