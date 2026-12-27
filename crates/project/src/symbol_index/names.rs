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
        let declarations = language::buffer_declarations(snapshot, self.path.path.as_std_path())?;
        let text = snapshot.text();
        let mut matches = declarations.into_iter().filter(|item| {
            item.name == self.name.as_str()
                && item.container == self.container.as_str()
                && item.kind == self.kind
                && signature(&text, &item.range, item.kind) == self.signature
        });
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

#[derive(Default)]
struct NameTable {
    candidates: Vec<StringMatchCandidate>,
    postings: Vec<Vec<(usize, usize)>>,
}

pub(super) struct Segment {
    pub(super) root: WorktreeId,
    pub(super) files: Vec<Arc<IndexedFile>>,
    types: NameTable,
    members: NameTable,
}

impl Segment {
    pub(super) fn new(root: WorktreeId, files: Vec<Arc<IndexedFile>>) -> Self {
        let mut types = NameTable::default();
        let mut members = NameTable::default();
        let mut keys = HashMap::default();
        for (file_index, file) in files.iter().enumerate() {
            for (record_index, record) in file.data.records.iter().enumerate() {
                let is_type = language::is_type_declaration(SymbolKind::from_proto(record.kind));
                let table = if is_type { &mut types } else { &mut members };
                let slot = *keys
                    .entry((is_type, record.name.as_str()))
                    .or_insert_with(|| {
                        let id = table.candidates.len();
                        table
                            .candidates
                            .push(StringMatchCandidate::new(id, record.name.clone()));
                        table.postings.push(Vec::new());
                        id
                    });
                if let Some(postings) = table.postings.get_mut(slot) {
                    postings.push((file_index, record_index));
                }
            }
        }
        Self {
            root,
            files,
            types,
            members,
        }
    }
}

struct Scored<'a> {
    file: &'a IndexedFile,
    record: &'a Record,
    score: f64,
    positions: Vec<usize>,
    exact: bool,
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
            let matches = match_strings(
                &table.candidates,
                leaf,
                StringMatchOptions {
                    case: Case::Ignore,
                    cancel_flag: Some(cancelled),
                    ..Default::default()
                },
            );
            let mut added = 0;
            'names: for matched in matches {
                let Some(postings) = table.postings.get(matched.candidate_id) else {
                    continue;
                };
                for &(file_index, record_index) in postings {
                    let Some(file) = segment.files.get(file_index) else {
                        continue;
                    };
                    if (file.ignored && !query.include_ignored)
                        || snapshot.invalid.contains(&file.path)
                        || query.excluded.contains(&file.path)
                    {
                        continue;
                    }
                    let Some(record) = file.data.records.get(record_index) else {
                        continue;
                    };
                    if !SymbolQuery::matches_container(
                        qualifier,
                        &record.container,
                        &file.path.path,
                    ) {
                        continue;
                    }
                    found.push(Scored {
                        file,
                        record,
                        score: matched.score,
                        positions: matched.positions.clone(),
                        exact: record.name.eq_ignore_ascii_case(leaf),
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
                name: hit.record.name.clone().into(),
                signature: hit.record.signature,
                kind: SymbolKind::from_proto(hit.record.kind),
                container: hit.record.container.clone().into(),
                range: hit.record.range.clone(),
                point: PointUtf16::new(hit.record.row, hit.record.column),
            },
            positions: hit.positions,
        })
        .collect()
}
