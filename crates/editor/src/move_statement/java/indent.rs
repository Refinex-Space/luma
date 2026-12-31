use super::{Change, Kind, Unit, first, indentation, last, line_start};
use gpui::App;
use language::{BufferSnapshot, Node};

pub(super) fn align(snapshot: &BufferSnapshot, unit: Unit<'_>, change: &mut Change, cx: &App) {
    let base = match unit.kind {
        Kind::Constant => {
            let Some(owner) = unit.container().and_then(|body| body.parent()) else {
                return;
            };
            let mut base = indentation(snapshot, first(owner));
            base.extend(
                snapshot
                    .language_indent_size_at(owner.start_byte(), cx)
                    .chars(),
            );
            base
        }
        Kind::Statement
            if matches!(
                unit.first.kind(),
                "if_statement"
                    | "for_statement"
                    | "while_statement"
                    | "enhanced_for_statement"
                    | "try_statement"
            ) =>
        {
            let Some(other) = &change.neighbor else {
                return;
            };
            let Some(peer) = unit.adjacent(other.rows.start > unit.rows().start) else {
                return;
            };
            if first(peer) != other.rows.start
                || last(peer) + 1 != other.rows.end
                || super::comment(peer)
            {
                return;
            }
            let base = indentation(snapshot, first(peer));
            if base == indentation(snapshot, unit.rows().start) {
                return;
            }
            base
        }
        Kind::Member => {
            let method = unit.last;
            if method.kind() != "method_declaration" {
                return;
            }
            let Some(name) = method.child_by_field_name("name") else {
                return;
            };
            if first(name) == first(method)
                || name.start_byte()
                    != line_start(snapshot, first(name)) + indentation(snapshot, first(name)).len()
            {
                return;
            }
            let base = indentation(snapshot, first(method));
            if base == indentation(snapshot, first(name)) {
                return;
            }
            base
        }
        _ => return,
    };

    let offset = snapshot.offset_to_point(change.range.start).row;
    let step = snapshot
        .language_indent_size_at(unit.first.start_byte(), cx)
        .chars()
        .collect::<String>();
    let mut formatted = String::with_capacity(change.replacement.len());
    for (index, line) in change.replacement.split_inclusive('\n').enumerate() {
        let output = offset + index as u32;
        let original = std::iter::once(&change.source)
            .chain(
                change
                    .neighbor
                    .as_ref()
                    .filter(|_| unit.kind == Kind::Constant),
            )
            .find_map(|slot| {
                let row = output
                    .checked_sub(slot.start)?
                    .checked_add(slot.rows.start)?;
                (row < slot.rows.end).then_some(row)
            });
        let Some(row) = original else {
            formatted.push_str(line);
            continue;
        };
        let body = line.trim_start_matches([' ', '\t']);
        if body.trim().is_empty() {
            formatted.push_str(line);
            continue;
        }
        if unit.kind == Kind::Member {
            if !unit
                .last
                .child_by_field_name("name")
                .is_some_and(|name| first(name) == row)
            {
                formatted.push_str(line);
                continue;
            }
            formatted.push_str(&base);
        } else {
            let Some(depth) = structural_depth(snapshot, row, unit.container()) else {
                formatted.push_str(line);
                continue;
            };
            formatted.push_str(&base);
            for _ in 0..depth {
                formatted.push_str(&step);
            }
        }
        formatted.push_str(body);
    }
    change.replacement = formatted;
}

fn structural_depth(buffer: &BufferSnapshot, row: u32, scope: Option<Node<'_>>) -> Option<usize> {
    let offset = line_start(buffer, row) + buffer.indent_size_for_line(row).len as usize;
    let layer = buffer.syntax_layer_at(offset)?;
    let mut node = layer.node().descendant_for_byte_range(offset, offset + 1)?;
    let mut depth = 0usize;
    while Some(node) != scope {
        match node.kind() {
            "block" | "constructor_body" | "class_body" | "switch_block"
                if first(node) < row && last(node) > row =>
            {
                depth += 1
            }
            "string_literal" | "text_block" | "block_comment" | "argument_list"
            | "formal_parameters" | "binary_expression"
                if first(node) < row =>
            {
                return None;
            }
            _ => {}
        }
        node = node.parent()?;
    }
    Some(depth)
}
