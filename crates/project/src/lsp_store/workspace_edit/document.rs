use anyhow::{Result, ensure};
use snippet::Snippet;
use std::{ops::Range, sync::Arc};
use text::{Bias, Edit, LineEnding, Rope};

#[cfg(test)]
mod tests;

type BufferEdit = (Range<usize>, Arc<str>);

#[derive(Default)]
pub(super) struct DocumentPlan {
    text: Rope,
    batches: Vec<Vec<BufferEdit>>,
    snippets: Vec<(Range<usize>, Snippet)>,
}

impl DocumentPlan {
    pub(super) fn new(text: Rope) -> Self {
        Self {
            text,
            batches: Vec::new(),
            snippets: Vec::new(),
        }
    }

    pub(super) fn text(&self) -> &Rope {
        &self.text
    }

    pub(super) fn batches(&self) -> &[Vec<BufferEdit>] {
        &self.batches
    }

    pub(super) fn snippets(&self) -> &[(Range<usize>, Snippet)] {
        &self.snippets
    }

    pub(super) fn stage(&mut self, edits: Vec<lsp::Edit>) -> Result<()> {
        if edits.is_empty() {
            self.batches.push(Vec::new());
            return Ok(());
        }

        let edits = replacements(&self.text, edits)?;
        // Reuse unmodified chunks and their UTF-16 summaries. Rebuilding
        // each file for a one-token change also retains two full strings.
        let mut result = Rope::new();
        let mut groups: Vec<Edit<usize>> = Vec::new();
        let mut snippets = Vec::new();
        let mut cursor = self.text.cursor(0);
        for (old, replacement) in edits {
            ensure!(cursor.offset() <= old.start, "Overlapping workspace edits");
            result.append(cursor.slice(old.start));
            let start = result.len();
            result.push(&replacement.text);
            let new = start..result.len();
            cursor.seek_forward(old.end);

            let unchanged = old.len() == replacement.text.len()
                && self
                    .text
                    .chunks_in_range(old.clone())
                    .flat_map(str::bytes)
                    .eq(replacement.text.bytes());
            if !replacement.tabstops.is_empty() {
                snippets.push((new.clone(), replacement));
            }
            if unchanged {
                continue;
            }

            // Servers can express a move as a large insert and a delete separated
            // by one untouched newline. Diff them together to preserve anchors.
            if let Some(previous) = groups.last_mut()
                && (previous.old.end == old.start
                    || (old.start - previous.old.end == 1
                        && self.text.chars_at(previous.old.end).next() == Some('\n')))
            {
                previous.old.end = old.end;
                previous.new.end = new.end;
            } else {
                groups.push(Edit { old, new });
            }
        }
        result.append(cursor.suffix());

        let mut batch = Vec::with_capacity(groups.len());
        for Edit { old, new } in groups {
            let before = self.text.chunks_in_range(old.clone()).collect::<String>();
            let after = result.chunks_in_range(new).collect::<String>();
            if before == after {
                continue;
            }
            if before.contains('\n') {
                batch.extend(
                    language::text_diff(&before, &after)
                        .into_iter()
                        .map(|(range, text)| {
                            (old.start + range.start..old.start + range.end, text)
                        }),
                );
            } else {
                batch.push((old, after.into()));
            }
        }

        self.rebase_snippets(&batch, &snippets);
        self.snippets.extend(snippets);
        self.snippets
            .sort_by_key(|(range, _)| (range.start, range.end));
        self.text = result;
        self.batches.push(batch);
        Ok(())
    }

    fn rebase_snippets(&mut self, batch: &[BufferEdit], snippets: &[(Range<usize>, Snippet)]) {
        let mut changes = batch.iter().peekable();
        let mut old_end = 0;
        let mut new_end = 0;
        self.snippets.retain_mut(|(range, _)| {
            // Insertions at either boundary stay outside the snippet. Interior
            // changes invalidate its relative tabstops, even if its size is stable.
            while let Some((old, replacement)) = changes.next_if(|(old, _)| old.end <= range.start)
            {
                new_end += old.start - old_end + replacement.len();
                old_end = old.end;
            }
            if changes.peek().is_some_and(|(old, _)| old.start < range.end) {
                return false;
            }
            let start = new_end + (range.start - old_end);
            *range = start..start + range.len();

            // A new snippet can supply different choices for unchanged text.
            let next = snippets.partition_point(|(new, _)| new.end <= range.start);
            snippets
                .get(next)
                .is_none_or(|(new, _)| new.start >= range.end)
        });
    }
}

fn replacements(rope: &Rope, edits: Vec<lsp::Edit>) -> Result<Vec<(Range<usize>, Snippet)>> {
    let offset = |position: lsp::Position| -> Result<usize> {
        let point = language::point_from_lsp(position);
        ensure!(
            rope.clip_point_utf16(point, Bias::Left) == point.0,
            "Invalid workspace edit UTF-16 position at {}:{}",
            position.line,
            position.character
        );
        Ok(rope.point_utf16_to_offset(point.0))
    };
    let mut replacements = Vec::with_capacity(edits.len());
    for edit in edits {
        let (range, replacement) = match edit {
            lsp::Edit::Plain(mut edit)
            | lsp::Edit::Annotated(lsp::AnnotatedTextEdit {
                text_edit: mut edit,
                ..
            }) => {
                LineEnding::normalize(&mut edit.new_text);
                (
                    edit.range,
                    Snippet {
                        text: edit.new_text,
                        tabstops: Vec::new(),
                    },
                )
            }
            lsp::Edit::Snippet(mut edit) => {
                // Parsing computes byte offsets, including inside choice defaults.
                LineEnding::normalize(&mut edit.snippet.value);
                (edit.range, Snippet::parse(&edit.snippet.value)?)
            }
        };
        ensure!(range.start <= range.end, "Reversed workspace edit range");
        replacements.push((offset(range.start)?..offset(range.end)?, replacement));
    }

    // Stable sorting keeps every same-position insertion in wire order and
    // places them before a replacement starting at that position.
    replacements.sort_by_key(|(range, _)| (range.start, range.end));
    replacements.dedup_by(|(range, replacement), (previous, existing)| {
        if range.start == range.end || range != previous || replacement.text != existing.text {
            return false;
        }
        if existing.tabstops.is_empty() {
            existing.tabstops = std::mem::take(&mut replacement.tabstops);
            true
        } else {
            replacement.tabstops.is_empty() || existing.tabstops == replacement.tabstops
        }
    });
    Ok(replacements)
}
