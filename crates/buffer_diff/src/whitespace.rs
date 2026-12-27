use imara_diff::{Algorithm, Diff, InternedInput, sources::lines};
use language::{DiffOptions, word_diff_ranges};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhitespacePolicy {
    #[default]
    Exact,
    TrimEdges,
    IgnoreAll,
}

impl WhitespacePolicy {
    pub(super) fn diff(self, before: &str, after: &str) -> Diff {
        if self == Self::Exact {
            return super::diff_lines(before, after);
        }
        // Keep one token per original row, including empty rows. Projecting the
        // histogram back to the source then needs no synthetic line numbers.
        let token = |line: &str| {
            let mut result = String::with_capacity(line.len());
            self.visit_line(line, |_, part| result.push_str(part));
            result
        };
        let mut input = InternedInput::default();
        input.update_before(lines(before).map(token));
        input.update_after(lines(after).map(token));
        let mut diff = Diff::compute(Algorithm::Histogram, &input);
        diff.postprocess_lines(&input);
        diff
    }

    fn visit_line(self, line: &str, mut keep: impl FnMut(usize, &str)) {
        let body = line.strip_suffix('\n').unwrap_or(line);
        match self {
            Self::Exact => keep(0, body),
            Self::TrimEdges => {
                let trimmed = body.trim_start();
                keep(body.len() - trimmed.len(), trimmed.trim_end());
            }
            Self::IgnoreAll => {
                let mut offset = 0;
                for part in body.split_inclusive(char::is_whitespace) {
                    keep(offset, part.trim_end());
                    offset += part.len();
                }
            }
        }
        if body.len() < line.len() {
            keep(body.len(), "\n");
        }
    }

    pub(super) fn word_ranges(
        self,
        before: &str,
        after: &str,
        options: DiffOptions,
    ) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
        if self == Self::Exact {
            return word_diff_ranges(before, after, options);
        }
        let before = ProjectedText::new(before, self);
        let after = ProjectedText::new(after, self);
        let (removed, added) = word_diff_ranges(&before.text, &after.text, options);
        (
            before.original_ranges(removed),
            after.original_ranges(added),
        )
    }
}

struct ProjectedText {
    text: String,
    // Each retained byte range maps to a contiguous span of the original UTF-8 text.
    spans: Vec<(Range<usize>, usize)>,
}

impl ProjectedText {
    fn new(source: &str, policy: WhitespacePolicy) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut spans = Vec::new();
        let mut offset = 0;
        for line in lines(source) {
            policy.visit_line(line, |start, part| {
                if !part.is_empty() {
                    let range = text.len()..text.len() + part.len();
                    spans.push((range, offset + start));
                    text.push_str(part);
                }
            });
            offset += line.len();
        }
        Self { text, spans }
    }

    fn original_ranges(&self, changes: Vec<Range<usize>>) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        for change in changes {
            let first = self
                .spans
                .partition_point(|(span, _)| span.end <= change.start);
            for (span, offset) in self.spans.iter().skip(first) {
                if span.start >= change.end {
                    break;
                }
                let start = change.start.max(span.start) - span.start;
                let end = change.end.min(span.end) - span.start;
                ranges.push(offset + start..offset + end);
            }
        }
        ranges
    }
}
