use super::*;
use ui::{
    ButtonCommon, ButtonLike, ButtonSize, ContextMenu, PopoverMenu, PopoverMenuHandle, Tooltip,
};

const RAIL: Pixels = px(24.);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableAxis {
    Row,
    Column,
}

pub(super) type TableMenuBuilder =
    Rc<dyn Fn(usize, TableAxis, &mut Window, &mut App) -> Option<Entity<ContextMenu>>>;

pub(super) type MoveTableAxis = Rc<dyn Fn(usize, usize, TableAxis, &mut Window, &mut App)>;

#[derive(Clone)]
struct DraggedAxis {
    document: gpui::EntityId,
    cell: Cell,
    source: usize,
    axis: TableAxis,
}

impl DraggedAxis {
    fn accepts(&self, document: gpui::EntityId, target: Cell) -> bool {
        self.document == document
            && self.cell.table == target.table
            && match self.axis {
                TableAxis::Row => {
                    self.cell.row != 0 && target.row != 0 && self.cell.row != target.row
                }
                TableAxis::Column => self.cell.column != target.column,
            }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Cell {
    pub table: usize,
    pub row: usize,
    pub column: usize,
}

#[derive(Default)]
pub(super) struct TableControls {
    pub(super) hovered: Option<Cell>,
    pub(super) selected: Option<(Cell, TableAxis)>,
}

impl MarkdownElement {
    pub fn on_move_table_axis(
        mut self,
        callback: impl Fn(usize, usize, TableAxis, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.move_table_axis = Some(Rc::new(callback));
        self
    }

    pub fn table_menu(
        mut self,
        builder: impl Fn(usize, TableAxis, &mut Window, &mut App) -> Option<Entity<ContextMenu>>
        + 'static,
    ) -> Self {
        self.table_menu = Some(Rc::new(builder));
        self
    }

    pub(super) fn with_table_rails(&self, wrapper: Div, table: usize) -> Div {
        let markdown = self.markdown.downgrade();
        // The trigger occludes the cell that brought it up. Testing the whole table
        // and both rails together prevents a hover-out/layout/hover-in loop.
        wrapper
            .pt(RAIL)
            .on_children_prepainted(move |bounds, window, cx| {
                let Some(grid) = bounds.first() else {
                    return;
                };
                let hover_area = grid.extend(Edges {
                    left: RAIL,
                    top: RAIL,
                    ..Default::default()
                });
                if hover_area.contains(&window.mouse_position()) {
                    return;
                }
                let Some(handle) = markdown.upgrade() else {
                    return;
                };
                let controls = &handle.read(cx).table_controls;
                if controls.selected.is_none()
                    && controls.hovered.is_some_and(|cell| cell.table == table)
                {
                    let hover = controls.hovered;
                    window.on_next_frame(move |window, cx| {
                        if hover_area.contains(&window.mouse_position()) {
                            return;
                        }
                        handle.update(cx, |md, cx| {
                            if md.table_controls.hovered == hover
                                && md.table_controls.selected.is_none()
                            {
                                md.table_controls.hovered = None;
                                cx.notify();
                            }
                        })
                    });
                }
            })
    }

    pub(super) fn decorate_table_cell(
        &self,
        cell_div: Div,
        cell: Cell,
        source_offset: usize,
        cx: &App,
    ) -> AnyDiv {
        let Some(menu) = self.table_menu.as_ref() else {
            return cell_div.into();
        };
        let controls = &self.markdown.read(cx).table_controls;
        let selected = controls.selected.is_some_and(|(selected, axis)| {
            selected.table == cell.table
                && match axis {
                    TableAxis::Row => selected.row == cell.row,
                    TableAxis::Column => selected.column == cell.column,
                }
        });
        let highlighted = controls.selected.map(|(cell, _)| cell).or(controls.hovered);
        let markdown = self.markdown.clone();
        let mut element = cell_div
            .id(("markdown-grid-cell", source_offset))
            .relative()
            .when(selected, |el| el.bg(cx.theme().colors().element_selected))
            .on_hover(move |hovered, _, cx| {
                if *hovered {
                    markdown.update(cx, |markdown, cx| {
                        if markdown.table_controls.hovered != Some(cell)
                            && markdown.table_controls.selected.is_none()
                        {
                            markdown.table_controls.hovered = Some(cell);
                            cx.notify();
                        }
                    });
                }
            });
        let document = self.markdown.entity_id();
        if let Some(reorder) = self.move_table_axis.clone() {
            element = element
                .drag_over::<DraggedAxis>(move |style, dragged, _, cx| {
                    if !dragged.accepts(document, cell) {
                        return style;
                    }
                    match dragged.axis {
                        TableAxis::Row => style
                            .border_t_2()
                            .border_color(cx.theme().colors().text_accent),
                        TableAxis::Column => style
                            .border_l_2()
                            .border_color(cx.theme().colors().text_accent),
                    }
                })
                .on_drop(move |dragged: &DraggedAxis, window, cx| {
                    if dragged.accepts(document, cell) {
                        reorder(dragged.source, source_offset, dragged.axis, window, cx);
                        cx.stop_propagation();
                    }
                });
        }
        if let Some(active) = highlighted.filter(|active| active.table == cell.table) {
            for axis in [TableAxis::Row, TableAxis::Column] {
                let show = match axis {
                    TableAxis::Row => cell.column == 0 && active.row == cell.row,
                    TableAxis::Column => cell.row == 0 && active.column == cell.column,
                };
                if !show {
                    continue;
                }
                let markdown = self.markdown.downgrade();
                let menu = menu.clone();
                let (label, id) = match axis {
                    TableAxis::Row => (ui::t("Row actions"), "markdown-row-grip"),
                    TableAxis::Column => (ui::t("Column actions"), "markdown-column-grip"),
                };
                let handle = PopoverMenuHandle::default();
                let dot_color = cx.theme().colors().text_muted;
                let (rows, columns) = match axis {
                    TableAxis::Row => (3, 2),
                    TableAxis::Column => (2, 3),
                };
                let dots = v_flex().gap(px(2.)).children((0..rows).map(|_| {
                    h_flex().gap(px(2.)).children(
                        (0..columns).map(|_| div().size(px(2.)).rounded_full().bg(dot_color)),
                    )
                }));
                let popover = PopoverMenu::new((id, source_offset))
                    .with_handle(handle.clone())
                    .menu(move |window, cx| {
                        let menu = menu(source_offset, axis, window, cx)?;
                        if let Some(markdown) = markdown.upgrade() {
                            markdown.update(cx, |markdown, cx| {
                                markdown.table_controls.selected = Some((cell, axis));
                                cx.subscribe(&menu, |markdown, _, _: &gpui::DismissEvent, cx| {
                                    markdown.table_controls.selected = None;
                                    markdown.table_controls.hovered = None;
                                    cx.notify();
                                })
                                .detach();
                                cx.notify();
                            });
                        }
                        Some(menu)
                    })
                    .trigger_with_tooltip(
                        ButtonLike::new((label, source_offset))
                            .aria_label(label)
                            .style(ButtonStyle::Transparent)
                            .size(ButtonSize::None)
                            .height(px(16.).into())
                            .width(px(16.))
                            .child(dots),
                        Tooltip::text(label),
                    );
                let (horizontal, vertical) = match axis {
                    TableAxis::Row => (px(4.), px(2.)),
                    TableAxis::Column => (px(2.), px(4.)),
                };
                let grip = div()
                    .absolute()
                    .left(horizontal)
                    .right(horizontal)
                    .top(vertical)
                    .bottom(vertical)
                    .rounded_md()
                    .debug_selector(move || id.into())
                    .group_hover("markdown-grip-rail", |style| {
                        style.bg(cx.theme().colors().element_hover)
                    })
                    .when(controls.selected == Some((cell, axis)), |this| {
                        this.bg(cx.theme().colors().element_selected)
                    });
                element = element.child(
                    div()
                        .id((id, source_offset))
                        .when(
                            self.move_table_axis.is_some()
                                && (axis == TableAxis::Column || cell.row > 0),
                            |trigger| {
                                trigger.on_drag(
                                    DraggedAxis {
                                        document,
                                        cell,
                                        source: source_offset,
                                        axis,
                                    },
                                    |_, _, _, cx| cx.new(|_| gpui::Empty),
                                )
                            },
                        )
                        .absolute()
                        .occlude()
                        .group("markdown-grip-rail")
                        .debug_selector(move || format!("{id}-rail"))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(move |_, window, cx| {
                            if !handle.is_deployed() {
                                handle.show(window, cx);
                            }
                            cx.stop_propagation();
                        })
                        .map(|trigger| match axis {
                            TableAxis::Row => trigger.left(-RAIL - px(1.)).top_0().w(RAIL).h_full(),
                            TableAxis::Column => {
                                trigger.top(-RAIL - px(1.)).left_0().h(RAIL).w_full()
                            }
                        })
                        .child(grip)
                        .child(popover),
                );
            }
        }
        element.into()
    }
}
