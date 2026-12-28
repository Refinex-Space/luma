use super::*;
use fuzzy_nucleo::{Case, StringMatchCandidate, StringMatchOptions, match_strings};
use gpui::SharedString;
use language::BufferSnapshot;
use text::PointUtf16;

#[derive(Debug, Clone)]
pub struct IndexedSymbol {
    pub path: ProjectPath,
    pub name: SharedString,
    pub container: SharedString,
    pub kind: SymbolKind,
    pub range: Range<usize>,
    pub point: PointUtf16,
    pub signature: u64,
}

pub fn signature(source: &str, range: &Range<usize>, kind: SymbolKind) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    if !matches!(
        kind,
        SymbolKind::Method | SymbolKind::Function | SymbolKind::Constructor
    ) {
        return 0;
    }
    let Some(suffix) = source.get(range.end..) else {
        return 0;
    };
    let mut hasher = DefaultHasher::new();
    // Do not turn removal of an overload into navigation to the next method
    // with that name. A method body is deliberately outside this identity.
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut separated = false;
    for (position, ch) in suffix.char_indices() {
        if position > 4096 {
            // A truncated signature cannot distinguish overloads. Require the
            // rest of this unusually long declaration to stay unchanged too.
            suffix.hash(&mut hasher);
            break;
        }
        match ch {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '{' | ';' | '=' if depth == 0 => break,
            _ if ch.is_whitespace() => {
                separated = true;
                continue;
            }
            _ => {}
        }
        // Keep token boundaries so parameter lists like (A bc) and (Ab c)
        // cannot become the same overload after an edit.
        if separated {
            ' '.hash(&mut hasher);
            separated = false;
        }
        ch.hash(&mut hasher);
    }
    hasher.finish()
}

impl IndexedSymbol {
    /// A stale offset may point at another overload, an ordinary reference,
    /// or even the middle of a code point. Resolve the declaration again on
    /// the destination snapshot before moving the caret.
    pub fn resolve(&self, snapshot: &BufferSnapshot) -> anyhow::Result<Option<Range<usize>>> {
        let path = self.path.path.as_std_path();
        let text = snapshot.text();
        let identifies = |item: &language::Declaration| {
            item.name == self.name.as_str()
                && item.container == self.container.as_str()
                && item.kind == self.kind
                && signature(&text, &item.range, item.kind) == self.signature
        };
        if text.get(self.range.clone()) == Some(self.name.as_str())
            && language::declaration_at(snapshot, &text, path, self.range.clone())
                .as_ref()
                .is_some_and(identifies)
        {
            return Ok(Some(self.range.clone()));
        }
        let declarations = language::buffer_declarations(snapshot, path)?;
        let mut matches = declarations.into_iter().filter(identifies);
        let Some(first) = matches.next() else {
            return Ok(None);
        };
        if first.range == self.range {
            return Ok(Some(first.range));
        }
        let Some(second) = matches.next() else {
            return Ok(Some(first.range));
        };
        Ok(std::iter::once(second)
            .chain(matches)
            .find(|d| d.range == self.range)
            .map(|d| d.range))
    }
}

#[derive(Debug)]
pub struct SymbolMatch {
    pub symbol: IndexedSymbol,
    pub positions: Vec<usize>,
}

pub struct SymbolQuery<'a> {
    pub text: &'a str,
    pub types: bool,
    pub members: bool,
    pub include_ignored: bool,
    pub limit: usize,
    pub excluded: &'a HashSet<ProjectPath>,
}

impl SymbolQuery<'_> {
    pub fn parts(text: &str) -> (&str, &str) {
        let text = text.trim();
        match text.rfind([':', '.', '#', '$']) {
            Some(position) => (
                text[..position].trim_end_matches(':'),
                &text[position + 1..],
            ),
            None => ("", text),
        }
    }

    /// An explicit acronym should find a complete set of camel-case initials
    /// before a partial, case-insensitive prefix or a loose subsequence.
    pub fn matches_initials(name: &str, query: &str) -> bool {
        query.len() > 1
            && query.bytes().all(|letter| letter.is_ascii_uppercase())
            && name.bytes().next() == query.bytes().next()
            && name
                .bytes()
                .filter(u8::is_ascii_uppercase)
                .eq(query.bytes())
    }

    pub fn matches_container(qualifier: &str, container: &str, path: &RelPath) -> bool {
        if qualifier.is_empty() {
            return true;
        }
        let normalized = |value: &str| {
            value
                .replace("::", ".")
                .replace(['/', '#', '$'], ".")
                .to_lowercase()
        };
        let container = normalized(container);
        let qualifier = normalized(qualifier);
        let file = normalized(
            path.as_unix_str()
                .rsplit_once('.')
                .map_or(path.as_unix_str(), |(stem, _)| stem),
        );
        let qualified = if container.is_empty() {
            file.clone()
        } else {
            format!("{file}.{container}")
        };
        [qualified.as_str(), file.as_str()].into_iter().any(|name| {
            name == qualifier
                || name
                    .strip_suffix(&qualifier)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
    }
}

struct NameTable {
    candidates: Box<[StringMatchCandidate]>,
    ends: Box<[usize]>,
    postings: Box<[(u32, u32)]>,
}

impl NameTable {
    fn occurrences(&self, id: usize) -> Option<&[(u32, u32)]> {
        let end = *self.ends.get(id)?;
        let start = if id == 0 { 0 } else { *self.ends.get(id - 1)? };
        self.postings.get(start..end)
    }
}

#[derive(Default)]
struct NameTableBuilder {
    candidates: Vec<StringMatchCandidate>,
    counts: Vec<usize>,
    pending: Vec<(usize, (u32, u32))>,
}

impl NameTableBuilder {
    fn add_name(&mut self, name: &SharedString) -> usize {
        let id = self.candidates.len();
        self.candidates
            .push(StringMatchCandidate::new(id, name.clone()));
        self.counts.push(0);
        id
    }

    fn finish(mut self) -> NameTable {
        // Count first, then scatter in source order. Each cursor starts at
        // its bucket's first slot and ends one past the last occurrence.
        let mut offset = 0;
        for count in &mut self.counts {
            let size = *count;
            *count = offset;
            offset += size;
        }
        let mut postings = vec![(0, 0); self.pending.len()];
        for (id, location) in self.pending {
            let cursor = &mut self.counts[id];
            postings[*cursor] = location;
            *cursor += 1;
        }
        NameTable {
            candidates: self.candidates.into_boxed_slice(),
            ends: self.counts.into_boxed_slice(),
            postings: postings.into_boxed_slice(),
        }
    }
}

pub(super) struct Segment {
    pub(super) root: WorktreeId,
    pub(super) files: Vec<Arc<IndexedFile>>,
    types: NameTable,
    members: NameTable,
}

impl Segment {
    pub(super) fn new(root: WorktreeId, files: Vec<Arc<IndexedFile>>) -> Self {
        let mut types = NameTableBuilder::default();
        let mut members = NameTableBuilder::default();
        let mut keys = HashMap::default();
        for (file_index, file) in files.iter().enumerate() {
            for (record_index, record) in file.data.records.iter().enumerate() {
                let is_type = language::is_type_declaration(SymbolKind::from_proto(record.kind));
                let table = if is_type { &mut types } else { &mut members };
                let slot = *keys
                    .entry((is_type, record.name.as_str()))
                    .or_insert_with(|| table.add_name(&record.name));
                // A segment has at most 96 files. Each source is capped at
                // 8 MiB and cached record counts are checked at load time.
                table.counts[slot] += 1;
                table
                    .pending
                    .push((slot, (file_index as u32, record_index as u32)));
            }
        }
        Self {
            root,
            files,
            types: types.finish(),
            members: members.finish(),
        }
    }
}

struct Scored<'a> {
    file: &'a IndexedFile,
    record: &'a Record,
    container: &'a SharedString,
    score: f64,
    positions: Vec<usize>,
    exact: bool,
    initials: bool,
}

pub(super) fn search(
    snapshot: &SymbolSnapshot,
    query: SymbolQuery<'_>,
    cancelled: &AtomicBool,
) -> Vec<SymbolMatch> {
    let (qualifier, leaf) = SymbolQuery::parts(query.text);
    let mut found = Vec::new();
    for segment in &snapshot.segments {
        for (enabled, table) in [
            (query.types, &segment.types),
            (query.members, &segment.members),
        ] {
            if !enabled {
                continue;
            }
            if cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            // With no leaf, nucleo returns candidates in input order. Walk them
            // lazily so the initial picker doesn't allocate a match per name.
            let matches = if leaf.is_empty() {
                itertools::Either::Left((0..table.candidates.len()).map(|id| (id, 0., Vec::new())))
            } else {
                itertools::Either::Right(
                    match_strings(
                        &table.candidates,
                        leaf,
                        StringMatchOptions {
                            case: Case::Ignore,
                            cancel_flag: Some(cancelled),
                            ..Default::default()
                        },
                    )
                    .into_iter()
                    .map(|matched| (matched.candidate_id, matched.score, matched.positions)),
                )
            };
            let mut added = 0;
            'names: for (candidate_id, score, positions) in matches {
                let Some(postings) = table.occurrences(candidate_id) else {
                    continue;
                };
                for &(file_index, record_index) in postings {
                    let Some(file) = segment.files.get(file_index as usize) else {
                        continue;
                    };
                    if (file.ignored && !query.include_ignored)
                        || snapshot.invalid.contains(&file.path)
                        || query.excluded.contains(&file.path)
                    {
                        continue;
                    }
                    let Some(record) = file.data.records.get(record_index as usize) else {
                        continue;
                    };
                    let Some(container) = file.data.containers.get(record.container as usize)
                    else {
                        continue;
                    };
                    if !SymbolQuery::matches_container(qualifier, container, &file.path.path) {
                        continue;
                    }
                    found.push(Scored {
                        file,
                        record,
                        container,
                        score,
                        positions: positions.clone(),
                        exact: record.name.eq_ignore_ascii_case(leaf),
                        initials: SymbolQuery::matches_initials(&record.name, leaf),
                    });
                    added += 1;
                    if added >= query.limit {
                        break 'names;
                    }
                }
            }
        }
    }
    found.sort_unstable_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| b.initials.cmp(&a.initials))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.record.name.cmp(&b.record.name))
            .then_with(|| a.file.path.cmp(&b.file.path))
            .then_with(|| a.record.range.start.cmp(&b.record.range.start))
    });
    found
        .into_iter()
        .take(query.limit)
        .map(|hit| SymbolMatch {
            symbol: IndexedSymbol {
                path: hit.file.path.clone(),
                name: hit.record.name.clone(),
                signature: hit.record.signature,
                kind: SymbolKind::from_proto(hit.record.kind),
                container: hit.container.clone(),
                range: hit.record.offsets(),
                point: PointUtf16::new(hit.record.row, hit.record.column),
            },
            positions: hit.positions,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_occurrences_keep_source_order_and_empty_tables() {
        let empty = NameTableBuilder::default().finish();
        assert!(empty.occurrences(0).is_none());
        let mut builder = NameTableBuilder::default();
        for name in ["first", "second", "third"] {
            builder.add_name(&SharedString::from(name));
        }
        for (slot, location) in [
            (0, (0, 0)),
            (1, (0, 1)),
            (0, (0, 2)),
            (2, (1, 0)),
            (0, (1, 1)),
            (1, (95, 80_000)),
        ] {
            builder.counts[slot] += 1;
            builder.pending.push((slot, location));
        }
        let table = builder.finish();
        assert_eq!(
            table.occurrences(0),
            Some([(0, 0), (0, 2), (1, 1)].as_slice())
        );
        assert_eq!(
            table.occurrences(1),
            Some([(0, 1), (95, 80_000)].as_slice())
        );
        assert_eq!(table.occurrences(2), Some([(1, 0)].as_slice()));
        assert!(table.occurrences(3).is_none());
    }
}
