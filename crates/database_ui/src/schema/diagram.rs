use super::{SchemaView, Table, console};
use database_core::Operation;
use gpui::{PathBuilder, canvas, point};
use ui::{Tooltip, prelude::*, t};
use util::ResultExt as _;

const WIDTH: f32 = 266.;
const HEADER: f32 = 34.;
const ROW: f32 = 26.;
const GAP: f32 = 76.;
const MARGIN: f32 = 26.;

struct Node {
    table: Table,
    x: f32,
    y: f32,
}

impl Node {
    fn center(&self, row: usize) -> f32 {
        self.y + HEADER + (row as f32 + 0.5) * ROW
    }
}

#[derive(Clone, Copy)]
struct Edge {
    start: (f32, f32),
    end: (f32, f32),
    direction: f32,
}

pub(super) struct Graph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    width: f32,
    height: f32,
}

impl Graph {
    pub(super) fn new(tables: Vec<Table>) -> Self {
        // Two lanes keep every edge in the gutter, clear of intervening tables.
        let columns = 2;
        let mut nodes = Vec::new();
        let mut y = MARGIN;
        let mut width = 0.0_f32;
        for (index, table) in tables.into_iter().enumerate() {
            let column = index % columns;
            if column == 0 && index > 0 {
                y = nodes
                    .iter()
                    .rev()
                    .take(columns)
                    .map(|node: &Node| node.y + HEADER + ROW * node.table.columns.len() as f32)
                    .fold(y, f32::max)
                    + GAP;
            }
            let x = MARGIN + column as f32 * (WIDTH + GAP);
            width = width.max(x + WIDTH + GAP);
            nodes.push(Node { table, x, y });
        }
        let mut edges = Vec::new();
        let mut height = 0.0_f32;
        for node in &nodes {
            height = height.max(node.y + HEADER + node.table.columns.len() as f32 * ROW + MARGIN);
            for (column, reference) in &node.table.foreign {
                let Some((target, field)) = reference.split_once('.') else {
                    continue;
                };
                // Catalogs return an unquoted table.column pair. Multiple dots are ambiguous.
                if field.contains('.') {
                    continue;
                }
                let Some(destination) = nodes.iter().find(|other| other.table.name == target)
                else {
                    continue;
                };
                let Some(from) = node
                    .table
                    .columns
                    .iter()
                    .position(|(name, _)| name == column)
                else {
                    continue;
                };
                let Some(to) = destination
                    .table
                    .columns
                    .iter()
                    .position(|(name, _)| name == field)
                else {
                    continue;
                };
                edges.push(Edge {
                    start: (
                        node.x + if node.x <= destination.x { WIDTH } else { 0. },
                        node.center(from),
                    ),
                    end: (
                        destination.x + if node.x < destination.x { 0. } else { WIDTH },
                        destination.center(to),
                    ),
                    direction: if node.x < destination.x { 1. } else { -1. },
                });
            }
        }
        Self {
            nodes,
            edges,
            width,
            height,
        }
    }

    #[cfg(test)]
    pub(super) fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

impl SchemaView {
    pub(super) fn zoom_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .child(
                IconButton::new("schema-zoom-out", IconName::Dash)
                    .aria_label(t("Zoom out"))
                    .tooltip(Tooltip::text(t("Zoom out")))
                    .disabled(self.scale <= 0.6)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom((this.scale - 0.1).max(0.6), cx);
                    })),
            )
            .child(
                Button::new("schema-reset", format!("{:.0}%", self.scale * 100.))
                    .label_size(LabelSize::Small)
                    .tooltip(Tooltip::text(t("Reset zoom")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom(1., cx);
                    })),
            )
            .child(
                IconButton::new("schema-zoom-in", IconName::Plus)
                    .aria_label(t("Zoom in"))
                    .tooltip(Tooltip::text(t("Zoom in")))
                    .disabled(self.scale >= 1.8)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.zoom((this.scale + 0.1).min(1.8), cx);
                    })),
            )
    }

    fn zoom(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.scroll
            .set_offset(self.scroll.offset() * (scale / self.scale));
        self.scale = scale;
        cx.notify();
    }

    pub(super) fn diagram(&self, graph: &Graph, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = self.scale;
        let edges = graph.edges.clone();
        let mut layout = div()
            .relative()
            .flex_none()
            .w(px(graph.width * scale))
            .h(px(graph.height * scale))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        let mut links = PathBuilder::stroke(px(1.5));
                        let position = |x, y| bounds.origin + point(px(x * scale), px(y * scale));
                        for (index, edge) in edges.iter().enumerate() {
                            let (start_x, start_y) = edge.start;
                            let (end_x, end_y) = edge.end;
                            let bend = if start_x == end_x {
                                start_x + 26.
                            } else {
                                (start_x + end_x) * 0.5
                            } + (index % 5) as f32 * 3.;
                            links.move_to(position(start_x, start_y));
                            links.line_to(position(bend, start_y));
                            links.line_to(position(bend, end_y));
                            links.line_to(position(end_x, end_y));
                            links.move_to(position(end_x - edge.direction * 7., end_y - 4.));
                            links.line_to(position(end_x, end_y));
                            links.line_to(position(end_x - edge.direction * 7., end_y + 4.));
                        }
                        if !edges.is_empty()
                            && let Some(path) = links.build().log_err()
                        {
                            window.paint_path(path, cx.theme().colors().text_accent.opacity(0.8));
                        }
                    },
                )
                .absolute()
                .size_full(),
            );
        let colors = cx.theme().colors();
        for (index, node) in graph.nodes.iter().enumerate() {
            let table = &node.table;
            let name = table.name.clone();
            let panel = self.panel.clone();
            let source = self.source.clone();
            let mut card = v_flex()
                .absolute()
                .left(px(node.x * scale))
                .top(px(node.y * scale))
                .w(px(WIDTH * scale))
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .overflow_hidden()
                .bg(colors.panel_background)
                .child(
                    h_flex()
                        .id(("schema-node", index))
                        .w_full()
                        .h(px(HEADER * scale))
                        .bg(colors.element_background)
                        .hover(|row| row.bg(colors.element_hover))
                        .cursor_pointer()
                        .gap_1()
                        .px(px(8. * scale))
                        .child(
                            Icon::new(IconName::Table)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .child(
                            div()
                                .text_size(px(14. * scale))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .truncate()
                                .child(name.clone()),
                        )
                        .tooltip(Tooltip::text(format!(
                            "{} · {}",
                            name,
                            t("Describe object")
                        )))
                        .on_click(move |_, window, cx| {
                            console::open(
                                panel.clone(),
                                source.clone(),
                                Operation::Describe(name.clone()),
                                None,
                                window,
                                cx,
                            )
                        }),
                );
            for (row, (name, definition)) in table.columns.iter().enumerate() {
                let references = table
                    .foreign
                    .iter()
                    .filter(|(field, _)| field == name)
                    .map(|(_, target)| target.as_str())
                    .collect::<Vec<_>>();
                let tooltip = format!(
                    "{name}  {definition}{}",
                    if references.is_empty() {
                        String::new()
                    } else {
                        format!(" → {}", references.join(", "))
                    }
                );
                card = card.child(
                    h_flex()
                        .id(("schema-column", index * 2048 + row))
                        .h(px(ROW * scale))
                        .w_full()
                        .gap_1()
                        .px(px(8. * scale))
                        .hover(|row| row.bg(colors.element_hover))
                        .when(!references.is_empty(), |row| {
                            row.child(
                                Icon::new(IconName::Link)
                                    .color(Color::Accent)
                                    .size(IconSize::XSmall),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13. * scale))
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .max_w(px(110. * scale))
                                .truncate()
                                .text_size(px(11. * scale))
                                .text_color(colors.text_muted)
                                .child(
                                    definition
                                        .replace(" PRIMARY KEY", " PK")
                                        .replace(" NOT NULL", " NN"),
                                ),
                        )
                        .tooltip(Tooltip::text(tooltip)),
                );
            }
            layout = layout.child(card);
        }
        div()
            .id("schema-scroll")
            .w_full()
            .flex_1()
            .min_h_0()
            .track_scroll(&self.scroll)
            .overflow_scroll()
            .child(layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_only_resolved_catalog_columns() {
        let table = |name: &str| Table {
            name: name.into(),
            columns: vec![("id".into(), "INT".into())],
            ..Default::default()
        };
        let mut child = table("child");
        child.foreign = vec![
            ("id".into(), "parent.id".into()),
            ("absent".into(), "parent.id".into()),
            ("id".into(), "parent.absent".into()),
            ("id".into(), "other.parent.id".into()),
        ];
        let graph = Graph::new(vec![child, table("parent")]);
        assert_eq!(graph.edges.len(), 1);
    }
}
