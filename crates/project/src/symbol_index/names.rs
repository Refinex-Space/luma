use super::*;
use fuzzy_nucleo::{Case, StringMatchCandidate, StringMatchOptions, StringMatcher};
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

#[derive(Clone, Debug)]
pub struct SymbolMatch {
    pub(super) version: documents::SymbolVersion,
    pub(super) score: f64,
    pub symbol: IndexedSymbol,
    pub line_range: std::ops::RangeInclusive<u32>,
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

    pub fn name_quality(title: &str, query: &str) -> u8 {
        if title.eq_ignore_ascii_case(query) {
            0
        } else if Self::matches_initials(title, query) {
            1
        } else if title
            .get(..query.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(query))
        {
            3
        } else {
            6
        }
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
    postings: Postings,
}

// Nucleo uses the opaque candidate id to break ties. Retain the original
// ordinal in the high word. The low word holds either a single location or
// the start of a length-prefixed list of locations for repeated names.
enum Postings {
    Inline(Box<[u32]>),
    Wide {
        ends: Box<[usize]>,
        locations: Box<[(u32, u32)]>,
    },
}

const LIST_FLAG: u32 = 1 << 31;
const RECORD_BITS: u32 = 24;
const RECORD_MASK: u32 = (1 << RECORD_BITS) - 1;

impl NameTable {
    fn ordinal(&self, id: usize) -> usize {
        match self.postings {
            Postings::Inline(_) => (id as u64 >> 32) as usize,
            Postings::Wide { .. } => id,
        }
    }

    fn occurrences(&self, ordinal: usize) -> Option<impl Iterator<Item = (u32, u32)> + '_> {
        let mut single = None;
        let mut compact: &[u32] = &[];
        let mut wide: &[(u32, u32)] = &[];
        match &self.postings {
            Postings::Inline(words) => {
                let value = self.candidates.get(ordinal)?.id as u32;
                if value & LIST_FLAG == 0 {
                    single = Some(value);
                } else {
                    let start = (value & !LIST_FLAG) as usize;
                    let (&count, rest) = words.get(start..)?.split_first()?;
                    compact = rest.get(..count as usize)?;
                }
            }
            Postings::Wide { ends, locations } => {
                let end = *ends.get(ordinal)?;
                let start = if ordinal == 0 {
                    0
                } else {
                    *ends.get(ordinal - 1)?
                };
                wide = locations.get(start..end)?;
            }
        }
        Some(
            single
                .into_iter()
                .chain(compact.iter().copied())
                .map(|value| (value >> RECORD_BITS, value & RECORD_MASK))
                .chain(wide.iter().copied()),
        )
    }

    fn posting_bytes(&self) -> usize {
        match &self.postings {
            Postings::Inline(words) => size_of_val(words.as_ref()),
            Postings::Wide { ends, locations } => {
                size_of_val(ends.as_ref()) + size_of_val(locations.as_ref())
            }
        }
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
        if usize::BITS < 64
            || self.pending.len() > LIST_FLAG as usize
            || self.counts.contains(&0)
            || self.pending.iter().any(|&(_, (file, record))| {
                file >= (LIST_FLAG >> RECORD_BITS) || record > RECORD_MASK
            })
        {
            return self.finish_wide();
        }
        let words = self
            .counts
            .iter()
            .filter(|&&count| count > 1)
            .map(|count| count + 1)
            .sum::<usize>();
        if words > LIST_FLAG as usize {
            return self.finish_wide();
        }
        let mut lists = Vec::with_capacity(words);
        for (candidate, count) in self.candidates.iter_mut().zip(&mut self.counts) {
            // Each name is registered as its first record is visited, so ordinal
            // and count are bounded by the number of pending records.
            candidate.id = ((candidate.id as u64) << 32) as usize;
            if *count > 1 {
                candidate.id |= LIST_FLAG as usize | lists.len();
                lists.push(*count as u32);
                let start = lists.len();
                lists.resize(start + *count, 0);
                *count = start;
            }
        }
        for (slot, (file, record)) in self.pending {
            let location = file << RECORD_BITS | record;
            let id = &mut self.candidates[slot].id;
            if *id & LIST_FLAG as usize == 0 {
                *id |= location as usize;
            } else {
                let cursor = &mut self.counts[slot];
                lists[*cursor] = location;
                *cursor += 1;
            }
        }
        NameTable {
            candidates: self.candidates.into_boxed_slice(),
            postings: Postings::Inline(lists.into_boxed_slice()),
        }
    }

    fn finish_wide(mut self) -> NameTable {
        let mut offset = 0;
        for count in &mut self.counts {
            let size = *count;
            *count = offset;
            offset += size;
        }
        let mut locations = vec![(0, 0); self.pending.len()];
        for (id, location) in self.pending {
            let cursor = &mut self.counts[id];
            locations[*cursor] = location;
            *cursor += 1;
        }
        NameTable {
            candidates: self.candidates.into_boxed_slice(),
            postings: Postings::Wide {
                ends: self.counts.into_boxed_slice(),
                locations: locations.into_boxed_slice(),
            },
        }
    }
}

#[derive(Default)]
pub struct PostingStats {
    pub names: usize,
    pub singletons: usize,
    pub wide_tables: usize,
    pub bytes: usize,
}

impl SymbolSnapshot {
    pub fn posting_stats(&self) -> PostingStats {
        let mut stats = PostingStats::default();
        for segment in &self.segments {
            for table in [&segment.types, &segment.members] {
                stats.names += table.candidates.len();
                stats.bytes += table.posting_bytes();
                match &table.postings {
                    Postings::Inline(_) => {
                        stats.singletons += table
                            .candidates
                            .iter()
                            .filter(|candidate| candidate.id as u32 & LIST_FLAG == 0)
                            .count();
                    }
                    Postings::Wide { ends, .. } => {
                        stats.wide_tables += 1;
                        let mut previous = 0;
                        for &end in ends {
                            stats.singletons += usize::from(end - previous == 1);
                            previous = end;
                        }
                    }
                }
            }
        }
        stats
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
    allowed: impl Fn(&ProjectPath) -> bool,
) -> Vec<SymbolMatch> {
    if query.limit == 0 || cancelled.load(Ordering::Acquire) {
        return Vec::new();
    }
    let (qualifier, leaf) = SymbolQuery::parts(query.text);
    let mut matcher = StringMatcher::new(
        leaf,
        StringMatchOptions {
            case: Case::Ignore,
            cancel_flag: Some(cancelled),
            ..Default::default()
        },
    );
    let mut found = Vec::new();
    for segment in &snapshot.segments {
        if snapshot
            .versions
            .get(&segment.root)
            .is_some_and(|version| !version.is_live())
        {
            continue;
        }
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
                itertools::Either::Right(matcher.match_candidates(&table.candidates).map(
                    |matched| {
                        (
                            table.ordinal(matched.candidate_id),
                            matched.score,
                            matched.positions,
                        )
                    },
                ))
            };
            let mut added = 0;
            'names: for (candidate_id, score, positions) in matches {
                let Some(postings) = table.occurrences(candidate_id) else {
                    continue;
                };
                for (file_index, record_index) in postings {
                    let Some(file) = segment.files.get(file_index as usize) else {
                        continue;
                    };
                    if (file.ignored && !query.include_ignored)
                        || snapshot.invalid.contains(&file.path)
                        || query.excluded.contains(&file.path)
                        || !allowed(&file.path)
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
    if cancelled.load(Ordering::Acquire) {
        return Vec::new();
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
        .filter(|hit| {
            snapshot
                .versions
                .get(&hit.file.path.worktree_id)
                .is_none_or(AnalysisVersion::is_live)
        })
        .take(query.limit)
        .map(|hit| SymbolMatch {
            version: documents::SymbolVersion::Indexed(hit.file.revision.clone()),
            score: hit.score,
            line_range: hit.record.item_rows.map_or_else(
                || hit.record.row..=hit.record.row,
                |[first, last]| first..=last,
            ),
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

    impl NameTable {
        fn locations(&self, ordinal: usize) -> Vec<(u32, u32)> {
            self.occurrences(ordinal).expect("candidate").collect()
        }
    }

    fn postings_for(locations: &[(u32, u32)]) -> NameTable {
        let mut builder = NameTableBuilder::default();
        let slot = builder.add_name(&"item".into());
        builder.counts[slot] = locations.len();
        builder
            .pending
            .extend(locations.iter().copied().map(|location| (slot, location)));
        builder.finish()
    }

    #[test]
    fn singleton_and_duplicate_positions_have_a_checked_wide_fallback() {
        let maximum = (127, (1 << 24) - 1);
        let single = postings_for(&[maximum]);
        assert_eq!(single.locations(0), vec![maximum]);
        if usize::BITS == 64 {
            assert_eq!(single.posting_bytes(), 0);
        }
        for locations in [
            vec![(95, 80_000), maximum],
            vec![(0, 0), (128, 0)],
            vec![(95, 1 << 24)],
            vec![(0, 256), (1, u32::MAX)],
        ] {
            let table = postings_for(&locations);
            assert_eq!(table.locations(0), locations);
            if locations.last() != Some(&maximum) {
                assert!(matches!(table.postings, Postings::Wide { .. }));
            }
        }
    }

    #[test]
    fn inline_identifiers_preserve_nucleo_tie_order() {
        let mut builder = NameTableBuilder::default();
        for (name, records) in [("cat", 1), ("car", 4), ("cap", 1), ("can", 2)] {
            let slot = builder.add_name(&name.into());
            builder.counts[slot] = records;
            for ordinal in 0..records {
                builder
                    .pending
                    .push((slot, (95 - slot as u32, ordinal as u32)));
            }
        }
        let original = builder.candidates.clone();
        let table = builder.finish();
        assert!(
            table
                .candidates
                .iter()
                .map(|candidate| candidate.id)
                .is_sorted()
        );
        let order = |candidates: &[StringMatchCandidate]| {
            fuzzy_nucleo::match_strings(candidates, "ca", StringMatchOptions::default())
                .into_iter()
                .map(|hit| hit.string)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&original), order(&table.candidates));
        if usize::BITS == 64 {
            assert_eq!(table.posting_bytes(), (4 + 2 + 2) * size_of::<u32>());
        }
    }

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
        assert_eq!(table.locations(0), vec![(0, 0), (0, 2), (1, 1)]);
        assert_eq!(table.locations(1), vec![(0, 1), (95, 80_000)]);
        assert_eq!(table.locations(2), vec![(1, 0)]);
        assert!(table.occurrences(3).is_none());
    }
}
