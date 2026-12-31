use super::{
    Change, Target, Unit, comment, first, indentation, interior_indent, javadoc, last, line_start,
    rows_range, separate_body, swap, text, transpose,
};
use gpui::App;
use language::{BufferSnapshot, HighlightSource, Node};
use std::ops::Range;
use util::ResultExt as _;

struct Entry {
    span: Range<usize>,
    rows: Range<u32>,
    separator: usize,
    punctuation: Option<char>,
}

impl Entry {
    fn read(snapshot: &BufferSnapshot, unit: Unit<'_>) -> Option<Self> {
        let rows = unit.rows();
        let span = rows_range(snapshot, &rows);
        if !text(snapshot, span.start..unit.first.start_byte())
            .trim()
            .is_empty()
        {
            return None;
        }
        let mut last = unit.last;
        while comment(last) {
            last = last.prev_named_sibling()?;
        }
        if last.kind() != "enum_constant" {
            return None;
        }
        let suffix = text(snapshot, last.end_byte()..span.end);
        let token = suffix.trim_start();
        let punctuation = token.chars().next().filter(|ch| matches!(ch, ',' | ';'));
        let separator = last.end_byte()
            + if punctuation.is_some() {
                suffix.len() - token.len()
            } else {
                0
            };
        let tail = token
            .get(usize::from(punctuation.is_some())..)?
            .trim_start();
        if !tail.is_empty()
            && !tail.starts_with("//")
            && !(tail.starts_with("/*") && tail.split_once("*/")?.1.trim().is_empty())
        {
            return None;
        }
        Some(Self {
            span,
            rows,
            separator,
            punctuation,
        })
    }

    fn replace(&self, offset: usize, wanted: Option<char>, result: &mut String) -> Option<()> {
        if self.punctuation == wanted {
            return Some(());
        }
        let pos = offset + self.separator - self.span.start;
        if let Some(current) = self.punctuation {
            if !result.get(pos..)?.starts_with(current) {
                return None;
            }
            result.remove(pos);
        }
        if let Some(separator) = wanted {
            if !result.is_char_boundary(pos) {
                return None;
            }
            result.insert(pos, separator);
        }
        Some(())
    }
}

pub(super) fn exchange(
    snapshot: &BufferSnapshot,
    unit: Unit<'_>,
    neighbor: Unit<'_>,
    down: bool,
) -> Option<Change> {
    let source = Entry::read(snapshot, unit)?;
    let target = Entry::read(snapshot, neighbor)?;
    let (left, right) = if down {
        (&source, &target)
    } else {
        (&target, &source)
    };
    if left.span.end > right.span.start {
        return None;
    }
    let gap = text(snapshot, left.span.end..right.span.start);
    match (left.punctuation, gap.trim()) {
        (Some(','), "") => {}
        (None, ",") => {}
        _ => return None,
    }
    let mut change = transpose(
        snapshot,
        source.rows.clone(),
        source.span.clone(),
        down,
        Target {
            rows: target.rows.clone(),
            range: target.span.clone(),
            indent: None,
        },
        true,
    )?;
    // Comments travel with the constant. Commas and the final semicolon are
    // properties of the destination slot, even when a comment follows them.
    left.replace(
        right.span.len() + gap.len(),
        right.punctuation,
        &mut change.replacement,
    )?;
    right.replace(0, left.punctuation, &mut change.replacement)?;
    Some(change)
}

pub(super) fn body(unit: Unit<'_>) -> Option<Node<'_>> {
    let mut node = unit.first;
    if comment(node) {
        node = node.next_named_sibling()?;
    }
    if node.kind() != "enum_declaration" {
        return None;
    }
    node.child_by_field_name("body")
        .filter(|n| n.kind() == "enum_body")
}

pub(super) fn enter(
    snapshot: &BufferSnapshot,
    unit: Unit<'_>,
    neighbor: Unit<'_>,
    block: Node<'_>,
    down: bool,
    cx: &App,
) -> Option<Change> {
    neighbor.bounds(snapshot)?;
    if !separate_body(block) {
        return None;
    }
    let mut cursor = block.walk();
    let mut members = None;
    let mut constant = None;
    for node in block.named_children(&mut cursor) {
        match node.kind() {
            "enum_body_declarations" => members = Some(node),
            "enum_constant" => constant = Some(node),
            _ => {}
        }
    }
    let mut insert_after = None;
    let boundary = if let Some(declarations) = members {
        let delimiter = declarations.child(0)?;
        if delimiter.kind() != ";" || delimiter.is_missing() {
            return None;
        }
        let mut end = last(delimiter);
        if down {
            let mut cursor = declarations.walk();
            for node in declarations.named_children(&mut cursor) {
                if first(node) > end {
                    break;
                }
                if !comment(node) {
                    return None;
                }
                end = last(node);
            }
            // With no members yet the grammar attaches the last comment
            // directly to the enum body, outside the declarations node.
            let mut tail = declarations.next_named_sibling();
            while let Some(node) = tail.filter(|node| first(*node) <= end && comment(*node)) {
                end = last(node);
                tail = node.next_named_sibling();
            }
        }
        end
    } else {
        let value = constant?;
        let mut separator = value;
        let mut end = last(value);
        let mut tail = value.next_sibling();
        while let Some(node) = tail {
            match node.kind() {
                "}" => break,
                "," => {
                    separator = node;
                    end = last(node);
                }
                _ if comment(node) => {
                    end = last(node);
                }
                _ => return None,
            }
            tail = node.next_sibling();
        }
        insert_after = Some(separator);
        end
    };
    if boundary >= last(block) {
        return None;
    }
    let rows = if down {
        neighbor.rows().start..boundary + 1
    } else {
        last(block)..neighbor.rows().end
    };
    let target = Target::across(snapshot, rows, interior_indent(snapshot, block, cx))?;
    let mut change = swap(snapshot, unit, down, target)?;
    if let Some(separator) = insert_after {
        let before = line_start(
            snapshot,
            if down {
                neighbor.rows().start
            } else {
                last(separator)
            },
        );
        if !down {
            let prefix = text(snapshot, before..change.range.start);
            change.replacement.insert_str(0, &prefix);
            change.range.start = before;
        }
        let position = separator.end_byte().checked_sub(before)?;
        if !change.replacement.is_char_boundary(position) {
            return None;
        }
        change.replacement.insert(position, ';');
        // The member section was empty. Keep a separating line at its
        // former position if another declaration precedes the new group.
        if down && unit.first.prev_named_sibling().is_some() {
            change.replacement.insert(0, '\n');
            change.source.start += 1;
            if let Some(neighbor) = &mut change.neighbor {
                neighbor.start += 1;
            }
            change.added_rows += 1;
        }
    }
    Some(change)
}

pub(super) fn leave_unterminated(
    snapshot: &BufferSnapshot,
    unit: Unit<'_>,
    owner: Node<'_>,
) -> Option<Change> {
    // A missing separator can make the parser close the enum prematurely.
    // Require a unique, error-free owner after a bounded speculative parse.
    if snapshot.len() > 16384
        || !owner.has_error()
        || !matches!(
            owner.parent()?.kind(),
            "enum_body_declarations" | "class_body"
        )
    {
        return None;
    }
    let block = owner.child_by_field_name("body")?;
    let closing = block.child(block.child_count().checked_sub(1)?)?;
    if !closing.is_missing() || closing.kind() != "}" {
        return None;
    }
    let constant = closing.prev_named_sibling()?;
    if constant.kind() != "enum_constant" || constant.has_error() {
        return None;
    }
    let mut source = text(snapshot, 0..snapshot.len());
    let delimiter = constant.end_byte();
    if !source.is_char_boundary(delimiter) {
        return None;
    }
    source.insert(delimiter, ';');
    let tree =
        HighlightSource::parse(source.as_str(), snapshot.language()?.grammar()?).log_err()?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let member = root
        .named_descendant_for_byte_range(unit.first.start_byte() + 1, unit.first.end_byte() + 1)?;
    let declarations = member.parent()?;
    if member.kind() != unit.first.kind()
        || declarations.kind() != "enum_body_declarations"
        || declarations.parent()?.parent()?.start_byte() != owner.start_byte()
    {
        return None;
    }
    let head = if let Some(doc) = owner.prev_named_sibling().filter(|n| javadoc(snapshot, *n)) {
        doc
    } else {
        owner
    };
    let target = Target::across(
        snapshot,
        first(head)..last(constant) + 1,
        indentation(snapshot, first(owner)),
    )?;
    swap(snapshot, unit, false, target)
}

pub(super) fn align_after_blank(
    snapshot: &BufferSnapshot,
    unit: Unit<'_>,
    change: &mut Change,
    cx: &App,
) {
    let Some(peer) = &change.neighbor else { return };
    if peer.rows.len() != 1 || !super::blank(snapshot, peer.rows.start) {
        return;
    }
    let Some(next) = unit.adjacent(true) else {
        return;
    };
    if next.kind() != "enum_constant" || first(next) != peer.rows.end {
        return;
    }
    let Some(owner) = unit.container().and_then(|body| body.parent()) else {
        return;
    };
    let mut desired = indentation(snapshot, first(owner));
    desired.extend(
        snapshot
            .language_indent_size_at(owner.start_byte(), cx)
            .chars(),
    );
    let current = indentation(snapshot, first(next));
    // Include the leading whitespace of the next slot, never its contents.
    if current != desired && next.start_byte() == line_start(snapshot, first(next)) + current.len()
    {
        change.range.end = next.start_byte();
        change.replacement.push('\n');
        change.replacement.push_str(&desired);
    }
}
