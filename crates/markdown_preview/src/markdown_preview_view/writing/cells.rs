use super::*;
use editor::MultiBufferSnapshot;
use markdown::parser::MarkdownTag;

pub(super) fn cells(
    parsed: &ParsedMarkdown,
    table: Range<usize>,
) -> impl Iterator<Item = Range<usize>> + '_ {
    parsed.events.iter().filter_map(move |(span, event)| {
        if !matches!(event, MarkdownEvent::Start(MarkdownTag::TableCell))
            || span.start < table.start
            || span.end > table.end
        {
            return None;
        }
        let bytes = parsed.source.as_bytes();
        let raw = parsed
            .source
            .get(span.clone())?
            .trim_end_matches(['\r', '\n']);
        // The parser synthesizes missing cells in ragged rows with a zero-length
        // range *after* the newline. Such a cell has no source slot to edit.
        if raw.is_empty()
            && (bytes.get(span.start) != Some(&b'|')
                || span
                    .start
                    .checked_sub(1)
                    .and_then(|previous| bytes.get(previous))
                    .is_none_or(|ch| *ch == b'\n'))
        {
            return None;
        }
        let leading = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        let text = raw.trim_matches([' ', '\t']);
        let start = span.start
            + if text.is_empty() {
                leading.div_ceil(2)
            } else {
                leading
            };
        Some(start..start + text.len())
    })
}

fn encoded_cell(value: &str, followed_by_separator: bool) -> String {
    let mut output = String::with_capacity(value.len());
    let mut escaped = false;
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push_str("<br>");
            }
            '|' if !escaped => output.push_str("\\|"),
            _ => output.push(ch),
        }
        escaped = ch == '\\' && !escaped;
    }
    if escaped && followed_by_separator {
        output.push(' ');
    }
    output
}

pub(super) fn constrain_edits(
    snapshot: &MultiBufferSnapshot,
    edits: &mut Vec<(Range<MultiBufferOffset>, Arc<str>)>,
) {
    if edits.is_empty() {
        return;
    }
    let before = snapshot.text();
    // Structural commands and remote edits can replace the whole table between
    // frames. An excerpt that now spans row separators is no longer an editable cell.
    if before.contains(['\n', '\r']) {
        edits.clear();
        return;
    }
    let mut proposed = before.clone();
    edits.sort_by_key(|(range, _)| range.start);
    let mut next_start = before.len();
    for (range, text) in edits.iter().rev() {
        if range.end.0 > next_start || before.get(range.start.0..range.end.0).is_none() {
            edits.clear();
            return;
        }
        proposed.replace_range(range.start.0..range.end.0, text);
        next_start = range.start.0;
    }
    let followed_by_separator = snapshot
        .point_to_buffer_offset(snapshot.len())
        .is_some_and(|(source, end)| source.chars_at(end.0).next() == Some('|'));
    let after = encoded_cell(&proposed, followed_by_separator);
    if proposed == after {
        return;
    }
    let prefix = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let suffix = before[prefix..]
        .chars()
        .rev()
        .zip(after[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    edits.clear();
    if before != after {
        edits.push((
            MultiBufferOffset(prefix)..MultiBufferOffset(before.len() - suffix),
            Arc::from(&after[prefix..after.len() - suffix]),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn writing_cell_encoding_protects_delimiters_and_breaks() {
        assert_eq!(encoded_cell("中|a\r\nb", true), "中\\|a<br>b");
        assert_eq!(encoded_cell("x\\|y", true), "x\\|y");
        assert_eq!(encoded_cell("x\\", true), "x\\ ");
        assert_eq!(encoded_cell("x\\", false), "x\\");
    }
}
