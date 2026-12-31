mod enum_members;
mod indent;

use super::{Change, Placement, indentation, line_end, line_start, rows_range, text};
use gpui::App;
use language::{BufferSnapshot, Node, Point, Selection};
use std::ops::Range;
use util::ResultExt as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Statement,
    Member,
    Import,
    Type,
    Constant,
    Case,
    Catch,
    Directive,
}

#[derive(Clone, Copy)]
struct Unit<'tree> {
    first: Node<'tree>,
    last: Node<'tree>,
    kind: Kind,
    trailing_lines: u32,
    selected_leading_space: bool,
}

fn first(node: Node<'_>) -> u32 {
    node.start_position().row as u32
}
fn last(node: Node<'_>) -> u32 {
    node.end_position().row as u32
}
fn comment(node: Node<'_>) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
}
fn class(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "class_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "annotation_type_declaration"
            | "enum_declaration"
    )
}

fn javadoc(snapshot: &BufferSnapshot, node: Node<'_>) -> bool {
    node.kind() == "block_comment"
        && snapshot
            .chars_at(node.start_byte())
            .take(3)
            .eq("/**".chars())
}

fn classify(node: Node<'_>) -> Option<Kind> {
    let parent = node.parent()?;
    match parent.kind() {
        "program" if class(node) => Some(Kind::Type),
        "program" if node.kind() == "import_declaration" => Some(Kind::Import),
        "class_body" | "interface_body" | "annotation_type_body" | "enum_body_declarations" => {
            Some(Kind::Member)
        }
        "enum_body" if node.kind() == "enum_constant" => Some(Kind::Constant),
        "block" | "constructor_body" if node.kind() != "explicit_constructor_invocation" => {
            Some(Kind::Statement)
        }
        "switch_block_statement_group" if node.kind() != "switch_label" => Some(Kind::Statement),
        "module_body" | "module_declaration_body" => Some(Kind::Directive),
        "switch_block" if matches!(node.kind(), "switch_rule" | "switch_block_statement_group") => {
            Some(Kind::Case)
        }
        "try_statement" | "try_with_resources_statement" if node.kind() == "catch_clause" => {
            Some(Kind::Catch)
        }
        _ => None,
    }
}

fn complete_unit(node: Node<'_>) -> bool {
    if !node.is_named() || node.is_error() || node.is_missing() {
        return false;
    }
    if !node.has_error() {
        return true;
    }
    // Tree-sitter inserts a missing semicolon after a complete anonymous class.
    // Its closing brace is still a reliable boundary while editing the next line.
    if node.kind() != "expression_statement"
        || node.child_count() != 2
        || !node
            .child(1)
            .is_some_and(|token| token.kind() == ";" && token.is_missing())
    {
        return false;
    }
    let Some(mut expression) = node.named_child(0).filter(|n| !n.has_error()) else {
        return false;
    };
    if expression.kind() == "assignment_expression" {
        let Some(right) = expression.child_by_field_name("right") else {
            return false;
        };
        expression = right;
    }
    expression.kind() == "object_creation_expression"
        && expression
            .named_child_count()
            .checked_sub(1)
            .and_then(|index| expression.named_child(index.try_into().ok()?))
            .is_some_and(|child| child.kind() == "class_body")
}

fn blank(snapshot: &BufferSnapshot, row: u32) -> bool {
    row <= snapshot.max_point().row
        && snapshot
            .text_for_range(line_start(snapshot, row)..line_end(snapshot, row))
            .all(|fragment| fragment.trim().is_empty())
}

fn empty_label(group: Node<'_>) -> bool {
    group.kind() == "switch_block_statement_group" && group.named_child_count() == 1
}

impl<'tree> Unit<'tree> {
    fn from_node(snapshot: &BufferSnapshot, mut node: Node<'tree>) -> Option<Self> {
        if comment(node) {
            if let Some(previous) = node
                .prev_named_sibling()
                .filter(|prev| last(*prev) == first(node))
            {
                node = previous;
            } else if javadoc(snapshot, node)
                && let Some(member) = node.next_named_sibling()
                && !comment(member)
                && matches!(
                    classify(member),
                    Some(Kind::Type | Kind::Member | Kind::Constant)
                )
            {
                node = member;
            }
        }
        if !complete_unit(node) {
            return None;
        }
        let kind = classify(node)?;
        let mut head = node;
        let mut tail = node;
        if kind == Kind::Case {
            // A chain of fall-through labels shares the following body.
            while let Some(previous) = head.prev_named_sibling().filter(|p| empty_label(*p)) {
                head = previous;
            }
            while empty_label(tail) {
                tail = tail
                    .next_named_sibling()
                    .filter(|n| n.kind() == "switch_block_statement_group")?;
            }
        }
        if matches!(kind, Kind::Member | Kind::Type | Kind::Constant)
            && !comment(head)
            && let Some(doc) = head.prev_named_sibling().filter(|n| javadoc(snapshot, *n))
        {
            head = doc;
        }
        while let Some(next) = tail
            .next_named_sibling()
            .filter(|n| comment(*n) && first(*n) == last(tail))
        {
            tail = next;
        }
        Some(Self {
            first: head,
            last: tail,
            kind,
            trailing_lines: 0,
            selected_leading_space: false,
        })
    }

    fn rows(&self) -> Range<u32> {
        // A closing brace can share its row with the following catch header.
        let end = last(self.last) + self.trailing_lines;
        first(self.first)..if self.kind == Kind::Catch && end > first(self.first) {
            end
        } else {
            end + 1
        }
    }

    fn adjacent(&self, down: bool) -> Option<Node<'tree>> {
        if down {
            self.last.next_named_sibling()
        } else {
            let previous = self.first.prev_named_sibling()?;
            if comment(previous)
                && self.container().is_some_and(|parent| {
                    matches!(parent.kind(), "block" | "class_body" | "constructor_body")
                        && header_end(parent) == Some(last(previous))
                })
            {
                return None;
            }
            Some(previous)
        }
    }

    fn validate(&self) -> Option<()> {
        let mut part = self.first;
        loop {
            if !complete_unit(part) || (!comment(part) && classify(part) != Some(self.kind)) {
                return None;
            }
            if part == self.last {
                return Some(());
            }
            part = part.next_named_sibling()?;
        }
    }

    fn container(&self) -> Option<Node<'tree>> {
        self.first.parent()
    }

    fn bounds(&self, snapshot: &BufferSnapshot) -> Option<Range<usize>> {
        self.validate()?;
        if self.kind == Kind::Catch {
            // Moving a trailing line comment before a same-line catch or
            // finally could comment out the rest of the handler chain.
            if comment(self.last) {
                return None;
            }
            return Some(self.first.start_byte()..self.last.end_byte());
        }
        let rows = rows_range(snapshot, &self.rows());
        if snapshot
            .text_for_range(rows.start..self.first.start_byte())
            .any(|fragment| !fragment.trim().is_empty())
        {
            return None;
        }
        if self.kind == Kind::Constant {
            return Some(rows.start..self.last.end_byte());
        }
        if snapshot
            .text_for_range(self.last.end_byte()..rows.end)
            .any(|fragment| !fragment.trim().is_empty())
        {
            return None;
        }
        Some(rows)
    }
}

fn containing<'tree>(
    snapshot: &BufferSnapshot,
    root: Node<'tree>,
    point: Point,
) -> Option<Unit<'tree>> {
    let start = line_start(snapshot, point.row);
    let end = line_end(snapshot, point.row);
    let mut at = start + indentation(snapshot, point.row).len();
    if at >= end {
        return None;
    }
    // A catch header normally starts on the preceding block's closing line.
    if snapshot.chars_at(at).next() == Some('}') {
        let suffix = at
            + 1
            + snapshot
                .chars_at(at + 1)
                .take_while(|c| matches!(c, ' ' | '\t'))
                .count();
        if suffix < end && snapshot.chars_at(suffix).take(5).eq("catch".chars()) {
            at = suffix;
        }
    }
    let mut node = root.descendant_for_byte_range(at, at + 1)?;
    loop {
        if node.is_error() || node.kind() == "explicit_constructor_invocation" {
            return None;
        }
        if classify(node).is_some() || javadoc(snapshot, node) {
            return Unit::from_node(snapshot, node);
        }
        node = node.parent()?;
    }
}

struct Group<'tree> {
    unit: Unit<'tree>,
    indices: Range<usize>,
}

pub(super) fn plan(
    snapshot: &BufferSnapshot,
    selections: &mut [Selection<Point>],
    down: bool,
    cx: &App,
) -> Option<Vec<Change>> {
    let language = snapshot.language()?;
    if let [selection] = selections
        && selection.is_empty()
    {
        let row = selection.start.row;
        let layer = snapshot.syntax_layer_at(selection.start)?;
        if layer.language != language || layer.node().has_changes() {
            return None;
        }
        let start = line_start(snapshot, row) + indentation(snapshot, row).len();
        let end = line_end(snapshot, row);
        let special = if start == end {
            Some(blank_line(snapshot, row, down)?)
        } else if end - start <= 16 && text(snapshot, start..end).trim_end() == "}" {
            Some(closing_brace(snapshot, layer.node(), row, down, cx)?)
        } else if layer.node().has_error() {
            split_anonymous_call(snapshot, layer.node(), row, down)
        } else {
            None
        };
        if let Some(change) = special {
            change.source.relocate(selection)?;
            return Some(vec![change]);
        }
    }
    let mut groups: Vec<Group<'_>> = Vec::new();
    for (index, selection) in selections.iter_mut().enumerate() {
        let layer = snapshot.syntax_layer_at(selection.start)?;
        if layer.language != language || layer.node().has_changes() {
            return None;
        }
        let root = layer.node();
        let mut end = selection.end;
        if end.column == 0 && end.row > selection.start.row {
            end.row -= 1;
        }
        let mut start = selection.start;
        while start.row < end.row && blank(snapshot, start.row) {
            start = Point::new(start.row + 1, 0);
        }
        let mut unit = containing(snapshot, root, start)?;
        let last_selected = end.row;
        while end.row > start.row && blank(snapshot, end.row) {
            end.row -= 1;
        }
        if end.row >= unit.rows().end && snapshot.point_to_offset(end) > unit.last.end_byte() {
            let last = containing(snapshot, root, end)?;
            if last.container() != unit.container() || last.kind != unit.kind {
                return None;
            }
            unit.last = last.last;
        }
        if unit.kind == Kind::Statement && last_selected >= unit.rows().end {
            unit.trailing_lines = last_selected + 1 - unit.rows().end;
        }
        if selection.start.row < unit.rows().start {
            unit.selected_leading_space = true;
            selection.start = Point::new(unit.rows().start, 0)
        }
        if selection.end.row > unit.rows().end
            || (unit.kind == Kind::Catch
                && selection.end.row == unit.rows().end
                && snapshot.point_to_offset(selection.end) <= unit.last.end_byte())
        {
            selection.end = Point::new(unit.rows().end, 0);
        }
        if let Some(previous) = groups.last_mut()
            && previous.unit.rows().end >= unit.rows().start
        {
            if previous.unit.kind != unit.kind || previous.unit.container() != unit.container() {
                return None;
            }
            if unit.last.end_byte() > previous.unit.last.end_byte() {
                previous.unit.last = unit.last;
                previous.unit.trailing_lines = unit.trailing_lines;
            }
            previous.indices.end = index + 1;
        } else {
            groups.push(Group {
                unit,
                indices: index..index + 1,
            });
        }
    }

    // Resolve every source and destination in one syntax revision. Do not
    // partially apply a multi-cursor command when the rotations collide.
    let single_group = groups.len() == 1;
    let mut changes: Vec<Change> = Vec::with_capacity(groups.len());
    let mut shift = 0u32;
    for group in groups {
        group.unit.validate()?;
        let mut change = movement(snapshot, group.unit, down, cx)?;
        indent::align(snapshot, group.unit, &mut change, cx);
        if single_group && group.unit.kind == Kind::Constant && down {
            enum_members::align_after_blank(snapshot, group.unit, &mut change, cx);
        }
        // A line moved past the final declaration must terminate its own row,
        // even if the previous last line lacked a newline.
        if change.range.end == snapshot.len() && !change.replacement.ends_with('\n') {
            change.replacement.push('\n');
            change.added_rows += 1;
        }
        change.source.start = change.source.start.checked_add(shift)?;
        if let Some(other) = &mut change.neighbor {
            other.start = other.start.checked_add(shift)?;
        }
        shift = shift.checked_add(change.added_rows)?;
        if changes
            .last()
            .is_some_and(|previous| previous.range.end > change.range.start)
        {
            return None;
        }
        for selection in selections.get_mut(group.indices)? {
            change.source.relocate(selection)?;
        }
        changes.push(change);
    }
    Some(changes)
}

struct Target {
    rows: Range<u32>,
    range: Range<usize>,
    indent: Option<String>,
}

fn movement(snapshot: &BufferSnapshot, unit: Unit<'_>, down: bool, cx: &App) -> Option<Change> {
    if let Some(body) = unbraced_destination(unit, down) {
        return surround(snapshot, unit, body, down, cx);
    }
    if let Some(near) = blank_target(snapshot, unit, down) {
        return swap(snapshot, unit, down, near);
    }
    let target = if let Some(node) = unit.adjacent(down) {
        if unit.kind == Kind::Member
            && !down
            && node.kind() == "enum_declaration"
            && node.has_error()
        {
            return enum_members::leave_unterminated(snapshot, unit, node);
        }
        let neighbor = Unit::from_node(snapshot, node)?;
        if neighbor.kind != unit.kind {
            return None;
        }
        if unit.kind == Kind::Constant {
            return enum_members::exchange(snapshot, unit, neighbor, down);
        }
        if unit.kind == Kind::Member
            && let Some(block) = enum_members::body(neighbor)
        {
            return enum_members::enter(snapshot, unit, neighbor, block, down, cx);
        }
        if down
            && let Some(block) = block_body(neighbor.first, true)
            && matches!(block.kind(), "block" | "class_body")
            && first(block) < last(block)
            && header_end(block).is_none()
        {
            return None;
        }
        if let Some(target) = enter(snapshot, neighbor, down, cx) {
            target
        } else {
            Target {
                rows: neighbor.rows(),
                range: neighbor.bounds(snapshot)?,
                indent: None,
            }
        }
    } else {
        leave(snapshot, unit, down, cx)?
    };
    swap(snapshot, unit, down, target)
}

fn blank_target(snapshot: &BufferSnapshot, unit: Unit<'_>, down: bool) -> Option<Target> {
    let source = unit.rows();
    let adjacent = if down {
        source.end
    } else {
        source.start.checked_sub(1)?
    };
    if !blank(snapshot, adjacent) {
        return None;
    }
    let neighbor = unit.adjacent(down);
    let can_cross = match unit.kind {
        Kind::Constant => {
            let suffix = text(
                snapshot,
                unit.last.end_byte()..line_end(snapshot, last(unit.last)),
            );
            !suffix.trim().ends_with(';')
        }
        Kind::Statement => true,
        Kind::Member => {
            let next = if down {
                adjacent.checked_add(1)?
            } else {
                adjacent.checked_sub(1)?
            };
            (unit.selected_leading_space && !down)
                || !blank(snapshot, next)
                    && neighbor.is_none_or(|other| {
                        unit.first.kind() == "field_declaration"
                            && (other.kind() == "field_declaration" || comment(other))
                    })
        }
        _ => false,
    };
    if !can_cross {
        return None;
    }
    let rows = adjacent..adjacent + 1;
    Some(Target {
        range: rows_range(snapshot, &rows),
        rows,
        indent: None,
    })
}

impl Target {
    fn across(snapshot: &BufferSnapshot, rows: Range<u32>, indent: String) -> Option<Self> {
        if rows.is_empty() || rows.end > snapshot.max_point().row.checked_add(1)? {
            return None;
        }
        Some(Self {
            range: rows_range(snapshot, &rows),
            rows,
            indent: Some(indent),
        })
    }
}

fn block_body(node: Node<'_>, down: bool) -> Option<Node<'_>> {
    match node.kind() {
        "block" => Some(node),
        "if_statement" if down => node.child_by_field_name("consequence"),
        "if_statement" => node
            .child_by_field_name("alternative")
            .or_else(|| node.child_by_field_name("consequence")),
        "for_statement"
        | "enhanced_for_statement"
        | "while_statement"
        | "do_statement"
        | "synchronized_statement"
        | "catch_clause"
        | "class_declaration"
        | "enum_declaration" => node.child_by_field_name("body"),
        _ => None,
    }
}

fn interior_indent(snapshot: &BufferSnapshot, block: Node<'_>, cx: &App) -> String {
    let base = block
        .parent()
        .filter(|node| class(*node))
        .map_or(first(block), first);
    let mut padding = indentation(snapshot, base);
    // Use the actual block's indentation, including a mixed tabs-and-spaces prefix.
    if let Some(child) = block.named_child(0)
        && first(child) > first(block)
    {
        let existing = indentation(snapshot, first(child));
        if existing.starts_with(&padding) && existing.len() > padding.len() {
            return existing;
        }
    }
    padding.extend(
        snapshot
            .language_indent_size_at(block.start_byte(), cx)
            .chars(),
    );
    padding
}

fn header_end(block: Node<'_>) -> Option<u32> {
    // A comment starting next to the opening brace belongs to the header,
    // including all continuation lines and any other same-line comments.
    let mut end = first(block);
    let mut cursor = block.walk();
    for child in block.named_children(&mut cursor) {
        if first(child) > end {
            break;
        }
        if !comment(child) {
            return None;
        }
        end = last(child);
    }
    (end < last(block)).then_some(end)
}

fn can_split(snapshot: &BufferSnapshot, at: usize) -> bool {
    if at == 0 || at == snapshot.len() {
        return true;
    }
    let Some(layer) = snapshot.syntax_layer_at(at) else {
        return false;
    };
    let token = layer.node().descendant_for_byte_range(at - 1, at + 1);
    !std::iter::successors(token, |node| node.parent()).any(|node| {
        matches!(
            node.kind(),
            "block_comment"
                | "line_comment"
                | "string_literal"
                | "character_literal"
                | "text_block"
        )
    })
}

fn separate_body(block: Node<'_>) -> bool {
    matches!(block.kind(), "block" | "class_body" | "enum_body")
        && first(block) < last(block)
        && !block.has_error()
        && header_end(block).is_some()
        && block
            .named_child_count()
            .checked_sub(1)
            .and_then(|index| block.named_child(index.try_into().ok()?))
            .is_none_or(|node| last(node) < last(block))
}

fn enter(snapshot: &BufferSnapshot, neighbor: Unit<'_>, down: bool, cx: &App) -> Option<Target> {
    let mut node = neighbor.first;
    if javadoc(snapshot, node) {
        node = node.next_named_sibling()?
    }
    if !matches!(neighbor.kind, Kind::Statement | Kind::Member)
        || (neighbor.kind == Kind::Member && node.kind() != "class_declaration")
        || (neighbor.kind == Kind::Statement && class(node))
    {
        return None;
    }
    neighbor.bounds(snapshot)?;
    let block = block_body(node, down)?;
    if !separate_body(block) {
        return None;
    }
    let rows = if down {
        neighbor.rows().start..header_end(block)? + 1
    } else {
        last(block)..neighbor.rows().end
    };
    Target::across(snapshot, rows, interior_indent(snapshot, block, cx))
}

fn leave(snapshot: &BufferSnapshot, unit: Unit<'_>, down: bool, cx: &App) -> Option<Target> {
    let mut block = unit.container()?;
    if block.kind() == "enum_body_declarations" {
        block = block.parent()?;
    }
    if !separate_body(block) {
        return None;
    }
    let parent = block.parent()?;
    let enclosing = match (unit.kind, parent.kind()) {
        (Kind::Member, "class_declaration" | "enum_declaration") => parent,
        (Kind::Statement, "if_statement") => {
            let consequence = parent.child_by_field_name("consequence")?;
            if let Some(alternative) = parent.child_by_field_name("alternative")
                && ((down && block == consequence) || (!down && block == alternative))
            {
                let other = if down { alternative } else { consequence };
                if !separate_body(other) {
                    return None;
                }
                return Target::across(
                    snapshot,
                    last(consequence)..header_end(alternative)? + 1,
                    interior_indent(snapshot, other, cx),
                );
            }
            parent
        }
        (Kind::Statement, "catch_clause") => {
            let adjacent = if down {
                parent.next_named_sibling()
            } else {
                parent.prev_named_sibling()
            }?;
            if adjacent.kind() != "catch_clause" {
                return None;
            }
            let other = block_body(adjacent, down)?;
            if !separate_body(other) {
                return None;
            }
            let rows = if down {
                last(block)..header_end(other)? + 1
            } else {
                last(other)..header_end(block)? + 1
            };
            return Target::across(snapshot, rows, interior_indent(snapshot, other, cx));
        }
        (
            Kind::Statement,
            "for_statement"
            | "enhanced_for_statement"
            | "while_statement"
            | "do_statement"
            | "synchronized_statement",
        ) => parent,
        (Kind::Statement, "block" | "constructor_body") => block,
        _ => return None,
    };
    // Stop at a method, initializer, anonymous class or the top-level type.
    let outer = Unit::from_node(snapshot, enclosing)?;
    if outer.kind != unit.kind && !(outer.kind == Kind::Type && class(unit.first)) {
        return None;
    }
    outer.bounds(snapshot)?;
    let rows = if down {
        last(block)..outer.rows().end
    } else {
        let end = if block.kind() == "enum_body" {
            first(unit.container()?)
        } else {
            header_end(block)?
        };
        outer.rows().start..end + 1
    };
    Target::across(snapshot, rows, indentation(snapshot, outer.rows().start))
}

fn swap(snapshot: &BufferSnapshot, unit: Unit<'_>, down: bool, target: Target) -> Option<Change> {
    let rows = unit.rows();
    let source = if unit.kind == Kind::Constant && blank(snapshot, target.rows.start) {
        let full = rows_range(snapshot, &rows);
        let suffix = text(snapshot, unit.last.end_byte()..full.end);
        if !matches!(suffix.trim(), "" | "," | ";") {
            return None;
        }
        full
    } else {
        unit.bounds(snapshot)?
    };
    transpose(
        snapshot,
        rows,
        source,
        down,
        target,
        unit.kind == Kind::Constant,
    )
}

fn transpose(
    snapshot: &BufferSnapshot,
    rows: Range<u32>,
    source: Range<usize>,
    down: bool,
    target: Target,
    allow_comma: bool,
) -> Option<Change> {
    let source_row = rows.start;
    let (first, second, left, right) = if down {
        (rows, target.rows, source, target.range)
    } else {
        (target.rows, rows, target.range, source)
    };
    if first.end > second.start
        || left.end > right.start
        || ![left.start, left.end, right.start, right.end]
            .into_iter()
            .all(|at| can_split(snapshot, at))
    {
        return None;
    }
    let gap = text(snapshot, left.end..right.start);
    if !(gap.trim().is_empty() || allow_comma && gap.trim() == ",") {
        return None;
    }
    let range = left.start..right.end;
    let mut replacement = String::with_capacity(range.len());
    for (span, is_source) in [(right, !down), (left, down)] {
        if is_source == down {
            replacement.push_str(&gap);
        }
        if is_source && let Some(destination) = &target.indent {
            let origin = indentation(snapshot, source_row);
            replacement.push_str(&reindent(snapshot, span, &origin, destination)?);
        } else {
            replacement.extend(snapshot.text_for_range(span));
        }
    }
    let early = Placement {
        start: first.start + (second.end - first.end),
        rows: first.clone(),
    };
    let late = Placement {
        start: first.start,
        rows: second,
    };
    let (source, other) = if down { (early, late) } else { (late, early) };
    Some(Change {
        range,
        replacement,
        source,
        neighbor: Some(other),
        added_rows: 0,
    })
}

fn reindent(snapshot: &BufferSnapshot, span: Range<usize>, from: &str, to: &str) -> Option<String> {
    let first_row = snapshot.offset_to_point(span.start).row;
    let content = text(snapshot, span);
    if from == to {
        return Some(content);
    }
    let mut replacement = String::with_capacity(content.len());
    for (index, line) in content.split('\n').enumerate() {
        if index > 0 {
            replacement.push('\n');
        }
        if line.trim().is_empty() {
            replacement.push_str(line);
            continue;
        }
        // Existing alignment within a wrapped expression is independent
        // of the statement's new nesting level.
        let row = first_row + index as u32;
        // All lines of a Java text block must shift by the same amount
        // as its closing delimiter, even inside a binary expression.
        if index > 0 && line.starts_with(to) && can_split(snapshot, line_start(snapshot, row)) {
            let at = line_start(snapshot, row) + snapshot.indent_size_for_line(row).len as usize;
            if let Some(node) = snapshot.syntax_ancestor(at..at)
                && std::iter::successors(Some(node), |node| node.parent())
                    .any(|ancestor| ancestor.kind() == "binary_expression" && first(ancestor) < row)
            {
                replacement.push_str(line);
                continue;
            }
        }
        let rest = line.strip_prefix(from)?;
        replacement.push_str(to);
        replacement.push_str(rest);
    }
    Some(replacement)
}

fn unbraced_destination<'tree>(unit: Unit<'tree>, down: bool) -> Option<Node<'tree>> {
    if unit.kind != Kind::Statement {
        return None;
    }
    let body = if let Some(neighbor) = unit.adjacent(down) {
        if !matches!(
            neighbor.kind(),
            "if_statement" | "while_statement" | "for_statement" | "enhanced_for_statement"
        ) {
            return None;
        }
        block_body(neighbor, down)?
    } else {
        let block = unit.container()?;
        let parent = block.parent()?;
        if parent.kind() != "if_statement" {
            return None;
        }
        let before = parent.child_by_field_name("consequence")?;
        let after = parent.child_by_field_name("alternative")?;
        match (down, block) {
            (true, branch) if branch == before => after,
            (false, branch) if branch == after => before,
            _ => return None,
        }
    };
    (body.kind() != "block").then_some(body)
}

fn surround(
    snapshot: &BufferSnapshot,
    unit: Unit<'_>,
    body: Node<'_>,
    down: bool,
    cx: &App,
) -> Option<Change> {
    // The moved statement must stay governed by the destination branch.
    // Create a block and move the text in a single edit, including on undo.
    let control = body.parent()?;
    if !complete_unit(control) || !complete_unit(body) || first(body) <= first(control) {
        return None;
    }
    let source = unit.bounds(snapshot)?;
    let rows = unit.rows();
    let body_rows = first(body)..last(body) + 1;
    let body_range = rows_range(snapshot, &body_rows);
    if snapshot
        .text_for_range(body_range.start..body.start_byte())
        .any(|part| !part.trim().is_empty())
        || !text(snapshot, body.end_byte()..body_range.end)
            .trim()
            .is_empty()
    {
        return None;
    }
    let header_start = if down { rows.end } else { first(control) };
    if header_start >= body_rows.start || !down && body_rows.end > rows.start {
        return None;
    }
    let header_range = header_start..body_rows.start;
    let header = text(snapshot, rows_range(snapshot, &header_range));
    let header = header.trim_end_matches([' ', '\t']);
    if !header.ends_with(')') && !header.ends_with("else") {
        return None;
    }
    let token_offset = line_start(snapshot, header_start) + header.len() - 1;
    let layer = snapshot.syntax_layer_at(token_offset)?;
    let token = layer
        .node()
        .descendant_for_byte_range(token_offset, token_offset + 1)?;
    if !matches!(token.kind(), ")" | "else") {
        return None;
    }
    let outer = indentation(snapshot, first(control));
    let wrapped = control.child_by_field_name("condition").map_or_else(
        || first(body) > first(control) + 1,
        |condition| last(condition) > first(control),
    );
    let layout =
        crate::java_braces::BlockLayout::new(snapshot, control.start_byte(), &outer, wrapped, cx);
    let extra = u32::from(layout.opening.starts_with('\n'));
    let opening = layout.opening;
    let inner = layout.body_indent;
    let closing = layout.closing_indent;
    let origin = indentation(snapshot, rows.start);
    let moved = reindent(snapshot, source.clone(), &origin, &inner)?;
    let controlled = reindent(
        snapshot,
        body_range.clone(),
        &indentation(snapshot, first(body)),
        &inner,
    )?;
    let (range, start, replacement) = if down {
        let destination = rows.start + (header_range.end - header_range.start) + extra;
        (
            source.start..body_range.end,
            destination,
            format!("{header}{opening}\n{moved}\n{controlled}\n{closing}}}"),
        )
    } else {
        let gap = text(snapshot, body_range.end..source.start);
        let tail = gap.strip_suffix('\n')?;
        (
            line_start(snapshot, header_start)..source.end,
            body_rows.end + extra,
            format!("{header}{opening}\n{controlled}\n{moved}\n{closing}}}{tail}"),
        )
    };
    Some(Change {
        range,
        replacement,
        source: Placement { rows, start },
        neighbor: None,
        added_rows: 1 + extra,
    })
}

fn closing_brace(
    snapshot: &BufferSnapshot,
    root: Node<'_>,
    row: u32,
    down: bool,
    cx: &App,
) -> Option<Change> {
    let at = line_start(snapshot, row) + indentation(snapshot, row).len();
    let close = root.descendant_for_byte_range(at, at + 1)?;
    let block = close.parent()?;
    if close.kind() != "}" || block.kind() != "block" || !separate_body(block) {
        return None;
    }
    let control = block.parent()?;
    if !matches!(
        control.kind(),
        "if_statement"
            | "for_statement"
            | "enhanced_for_statement"
            | "while_statement"
            | "synchronized_statement"
            | "block"
    ) {
        return None;
    }
    let outside = if control.kind() == "block" {
        block
    } else {
        control
    };
    if last(outside) != row || classify(outside) != Some(Kind::Statement) {
        return None;
    }
    let (next, indent) = if down {
        (
            outside.next_named_sibling()?,
            interior_indent(snapshot, block, cx),
        )
    } else {
        let index = block.named_child_count().checked_sub(1)?;
        (
            block.named_child(index.try_into().ok()?)?,
            indentation(snapshot, first(outside)),
        )
    };
    let moving = Unit::from_node(snapshot, next)?;
    if moving.kind != Kind::Statement {
        return None;
    }
    let target = Target::across(snapshot, row..row + 1, indent)?;
    let mut change = swap(snapshot, moving, !down, target)?;
    std::mem::swap(&mut change.source, change.neighbor.as_mut()?);
    Some(change)
}

fn blank_line(snapshot: &BufferSnapshot, row: u32, down: bool) -> Option<Change> {
    let peer = if down {
        row.checked_add(1)?
    } else {
        row.checked_sub(1)?
    };
    if peer > snapshot.max_point().row {
        return None;
    }
    let start = line_start(snapshot, row);
    let scope = snapshot.syntax_ancestor(start..start)?;
    if !matches!(
        scope.kind(),
        "class_body" | "block" | "constructor_body" | "interface_body" | "enum_body_declarations"
    ) {
        return None;
    }
    if !can_split(snapshot, line_start(snapshot, peer))
        || !can_split(snapshot, line_end(snapshot, peer))
    {
        return None;
    }
    let low = row.min(peer);
    let high = row.max(peer);
    let range = rows_range(snapshot, &(low..high + 1));
    let first = text(snapshot, rows_range(snapshot, &(low..low + 1)));
    let second = text(snapshot, rows_range(snapshot, &(high..high + 1)));
    Some(Change {
        range,
        replacement: format!("{second}\n{first}"),
        source: Placement {
            rows: row..row + 1,
            start: peer,
        },
        neighbor: Some(Placement {
            rows: peer..peer + 1,
            start: row,
        }),
        added_rows: 0,
    })
}

fn split_anonymous_call(
    snapshot: &BufferSnapshot,
    root: Node<'_>,
    row: u32,
    down: bool,
) -> Option<Change> {
    // In an unfinished anonymous assignment, Java's incremental parser may
    // consume the next statement as a field access on the anonymous object.
    // Verify both sides with a virtual semicolon, without inserting it into
    // the document or accepting arbitrary error recovery as a boundary.
    let previous = row.checked_sub(1)?;
    let end = line_end(snapshot, previous);
    let brace = root.descendant_for_byte_range(end.checked_sub(1)?, end)?;
    let body = brace.parent()?;
    if brace.kind() != "}"
        || body.kind() != "class_body"
        || body.has_error()
        || body.parent()?.kind() != "object_creation_expression"
    {
        return None;
    }
    let merged = std::iter::successors(Some(body), |n| n.parent())
        .find(|n| n.kind() == "expression_statement")?;
    if !merged.has_error()
        || first(merged) >= row
        || last(merged) < row
        || classify(merged) != Some(Kind::Statement)
    {
        return None;
    }
    let joined = first(merged)..last(merged) + 1;
    let span = rows_range(snapshot, &joined);
    if span.len() > 16384
        || merged.end_byte() != span.end
        || !text(snapshot, span.start..merged.start_byte())
            .trim()
            .is_empty()
    {
        return None;
    }
    let prefix = "class Sample { void run() { ";
    let source = format!(
        "{prefix}{};{} }} }}",
        text(snapshot, merged.start_byte()..end),
        text(snapshot, end..span.end)
    );
    let grammar = snapshot.language()?.grammar()?;
    let parsed = language::HighlightSource::parse(source.as_str(), grammar).log_err()?;
    let corrected = parsed.root_node();
    if corrected.has_error() {
        return None;
    }
    let boundary = prefix.len() + end - merged.start_byte() + 1;
    let first_statement = corrected.named_descendant_for_byte_range(prefix.len(), boundary)?;
    let second = first_statement.next_named_sibling()?;
    if first_statement.kind() != "expression_statement"
        || first_statement.byte_range() != (prefix.len()..boundary)
        || second.kind() != "expression_statement"
        || second.next_named_sibling().is_some()
        || second.start_position().row != usize::try_from(row - joined.start).ok()?
    {
        return None;
    }
    let rows = row..joined.end;
    let target = if down {
        let neighbor = Unit::from_node(snapshot, merged.next_named_sibling()?)?;
        if neighbor.kind != Kind::Statement {
            return None;
        }
        Target {
            rows: neighbor.rows(),
            range: neighbor.bounds(snapshot)?,
            indent: None,
        }
    } else {
        let prior = joined.start..row;
        Target {
            range: rows_range(snapshot, &prior),
            rows: prior,
            indent: None,
        }
    };
    let source = rows_range(snapshot, &rows);
    transpose(snapshot, rows, source, down, target, false)
}
