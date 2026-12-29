use super::*;
use fuzzy_nucleo::{Case, StringMatchCandidate, StringMatchOptions, StringMatcher};
use language::{Buffer, BufferSnapshot};
use std::{cell::OnceCell, num::NonZeroUsize};
use util::ResultExt;

/// The disk view and live documents are captured in one foreground update.
/// Neither unsaved content nor an open document's identity enters the disk cache.
pub struct DocumentSnapshot {
    disk: SymbolSnapshot,
    masked: HashSet<ProjectPath>,
    documents: Vec<Document>,
}

struct Document {
    path: ProjectPath,
    snapshot: BufferSnapshot,
    version: Arc<OpenVersion>,
    ignored: bool,
}

#[derive(Clone, Debug)]
pub(super) enum SymbolVersion {
    Indexed(Revision),
    Open(Arc<OpenVersion>),
}

#[derive(Debug)]
pub(super) struct OpenVersion {
    buffer: gpui::EntityId,
    version: clock::Global,
    language: Option<LanguageId>,
    entry: Option<Entry>,
}

fn item_rows(snapshot: &BufferSnapshot, range: &Range<usize>) -> std::ops::RangeInclusive<u32> {
    let start = snapshot.offset_to_point(range.start).row;
    let end = snapshot.offset_to_point(range.end);
    start
        ..=end
            .row
            .saturating_sub(u32::from(end.column == 0 && end.row > start))
}

impl SymbolMatch {
    /// An attachment must name this exact declaration, never a nearby
    /// overload or an enclosing type returned by a containing-range lookup.
    pub fn excerpt_range(&self, snapshot: &BufferSnapshot) -> anyhow::Result<Option<Range<usize>>> {
        let symbol = &self.symbol;
        let declarations = snapshot.shared_declarations(symbol.path.path.as_std_path())?;
        let Some(item) = declarations.iter().find(|item| {
            item.range == symbol.range
                && item.name == symbol.name.as_str()
                && item.kind == symbol.kind
                && item.container == symbol.container.as_str()
        }) else {
            return Ok(None);
        };
        let Some(range) = &item.item_range else {
            return Ok(None);
        };
        if !range.contains(&item.range.start)
            || item.range.end > range.end
            || item_rows(snapshot, range) != self.line_range
            || snapshot.offset_to_point_utf16(item.range.start) != symbol.point
            || (matches!(
                item.kind,
                SymbolKind::Method | SymbolKind::Function | SymbolKind::Constructor
            ) && signature(&snapshot.text(), &item.range, item.kind) != symbol.signature)
        {
            return Ok(None);
        }
        Ok(Some(range.clone()))
    }

    /// Recheck in the foreground before consuming an asynchronous result.
    /// Reopening the same path must not adopt an older document's contents.
    pub fn is_current(&self, project: &Project, cx: &App) -> bool {
        let path = &self.symbol.path;
        let entry = project.entry_for_path(path, cx);
        let open = project.get_open_buffer(path, cx);
        match &self.version {
            SymbolVersion::Indexed(revision) => {
                entry.is_some_and(|entry| {
                    entry.id == revision.id
                        && entry.inode == revision.inode
                        && entry.mtime == revision.mtime
                        && entry.size == revision.size
                }) && open.as_ref().is_none_or(|buffer| {
                    !buffer.read(cx).is_dirty() && !buffer.read(cx).has_conflict()
                })
            }
            SymbolVersion::Open(proof) => {
                entry == proof.entry.as_ref()
                    && open.as_ref().is_some_and(|handle| {
                        let buffer = handle.read(cx);
                        handle.entity_id() == proof.buffer
                            && buffer.version() == proof.version
                            && buffer.language().map(|language| language.id()) == proof.language
                            && buffer.file().is_some_and(|file| {
                                !file.disk_state().is_deleted()
                                    && !file.is_private()
                                    && ProjectPath::from_file(file.as_ref(), cx) == *path
                            })
                    })
            }
        }
    }
}

impl SymbolIndex {
    pub fn snapshot_with_documents(
        &self,
        visible: impl IntoIterator<Item = Entity<Buffer>>,
        cx: &App,
    ) -> DocumentSnapshot {
        let project = self.project.read(cx);
        let disk = self.snapshot();
        let mut masked = HashSet::default();
        let mut documents = Vec::new();
        for handle in visible.into_iter().chain(
            project
                .opened_buffers(cx)
                .into_iter()
                .filter(|handle| handle.read(cx).is_dirty()),
        ) {
            let buffer = handle.read(cx);
            let Some(file) = buffer.file() else { continue };
            let path = ProjectPath::from_file(file.as_ref(), cx);
            // Mask the whole file, even if parsing fails, policy rejects the
            // live document or the edit removed its very last declaration.
            if project.get_open_buffer(&path, cx).as_ref() != Some(&handle)
                || !masked.insert(path.clone())
                || file.disk_state().is_deleted()
                || file.is_private()
            {
                continue;
            }
            let ignored = !can_navigate(project, &path, false, cx);
            if ignored && !can_navigate(project, &path, true, cx) {
                continue;
            }
            documents.push(Document {
                ignored,
                version: Arc::new(OpenVersion {
                    buffer: handle.entity_id(),
                    version: buffer.version(),
                    language: buffer.language().map(|language| language.id()),
                    entry: project.entry_for_path(&path, cx).cloned(),
                }),
                snapshot: buffer.snapshot(),
                path,
            });
        }
        DocumentSnapshot {
            disk,
            documents,
            masked,
        }
    }
}

impl DocumentSnapshot {
    pub fn search(
        &self,
        query: SymbolQuery<'_>,
        cancelled: &AtomicBool,
        allowed: impl Fn(&ProjectPath) -> bool,
    ) -> Vec<SymbolMatch> {
        self.search_for(query, SearchPurpose::Navigation, cancelled, allowed)
    }

    /// Require a complete item before limiting results. A declaration header
    /// alone is still useful for navigation while the user is typing.
    pub fn search_excerpts(
        &self,
        query: SymbolQuery<'_>,
        cancelled: &AtomicBool,
        allowed: impl Fn(&ProjectPath) -> bool,
    ) -> Vec<SymbolMatch> {
        self.search_for(query, SearchPurpose::Excerpt, cancelled, allowed)
    }

    fn search_for(
        &self,
        query: SymbolQuery<'_>,
        purpose: SearchPurpose,
        cancelled: &AtomicBool,
        allowed: impl Fn(&ProjectPath) -> bool,
    ) -> Vec<SymbolMatch> {
        let Some(limit) = NonZeroUsize::new(query.limit) else {
            return Vec::new();
        };
        let (qualifier, leaf) = SymbolQuery::parts(query.text);
        let mut sources = Vec::new();
        for document in &self.documents {
            if cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            let path = &document.path;
            if (!query.include_ignored && document.ignored)
                || query.excluded.contains(path)
                || !allowed(path)
                || self
                    .disk
                    .versions
                    .get(&path.worktree_id)
                    .is_some_and(|version| !version.is_live())
            {
                continue;
            }
            if let Some(items) = document
                .snapshot
                .shared_declarations(path.path.as_std_path())
                .log_err()
            {
                sources.push((document, items, OnceCell::<String>::new()));
            }
        }
        let mut candidates = Vec::new();
        let mut locations = Vec::new();
        for (document, items, source) in &sources {
            for item in items.iter() {
                let is_type = language::is_type_declaration(item.kind);
                if (purpose == SearchPurpose::Excerpt
                    && item.item_range.as_ref().is_none_or(|range| {
                        range.start > item.range.start
                            || range.end < item.range.end
                            || range.end > document.snapshot.len()
                    }))
                    || (is_type && !query.types)
                    || (!is_type && !query.members)
                    || !SymbolQuery::matches_container(
                        qualifier,
                        &item.container,
                        &document.path.path,
                    )
                {
                    continue;
                }
                candidates.push(StringMatchCandidate::new(
                    locations.len(),
                    item.name.clone(),
                ));
                locations.push((*document, source, item));
            }
        }
        let mut disk = names::search(&self.disk, query, purpose, cancelled, |path| {
            !self.masked.contains(path) && allowed(path)
        });
        if cancelled.load(Ordering::Acquire) {
            return Vec::new();
        }
        if candidates.is_empty() {
            return disk;
        }
        let mut matcher = StringMatcher::new(
            leaf,
            StringMatchOptions {
                case: Case::Ignore,
                cancel_flag: Some(cancelled),
                ..Default::default()
            },
        );
        let mut best = names::BestMatches::new(limit.get());
        if !matcher.visit_all_matches(&candidates, |hit| {
            let Some(&(document, source, item)) = locations.get(hit.candidate.id) else {
                return;
            };
            let rank = names::Rank::new(
                leaf,
                hit.score,
                &item.name,
                &document.path,
                item.range.start,
            );
            best.consider(rank, || Some((document, source, item, hit.positions())));
        }) {
            return Vec::new();
        }
        let open = best
            .sorted()
            .map(|(score, (document, source, item, positions))| {
                let signature = match item.kind {
                    SymbolKind::Method | SymbolKind::Function | SymbolKind::Constructor => {
                        signature(
                            source.get_or_init(|| document.snapshot.text()),
                            &item.range,
                            item.kind,
                        )
                    }
                    _ => 0,
                };
                SymbolMatch {
                    line_range: item_rows(
                        &document.snapshot,
                        item.item_range.as_ref().unwrap_or(&item.range),
                    ),
                    symbol: IndexedSymbol {
                        path: document.path.clone(),
                        point: document.snapshot.offset_to_point_utf16(item.range.start),
                        name: item.name.clone().into(),
                        container: item.container.clone().into(),
                        kind: item.kind,
                        signature,
                        range: item.range.clone(),
                    },
                    positions,
                    version: SymbolVersion::Open(document.version.clone()),
                    score,
                }
            });
        disk.extend(open);
        if cancelled.load(Ordering::Acquire) {
            return Vec::new();
        }
        // Both groups used the same total order, so merging their top K
        // gives the same prefix as ranking the entire union.
        disk.sort_unstable_by(|left, right| left.rank(leaf).compare(&right.rank(leaf)));
        disk.into_iter()
            .filter_map(|hit| {
                self.disk
                    .versions
                    .get(&hit.symbol.path.worktree_id)
                    .is_none_or(AnalysisVersion::is_live)
                    .then_some(hit)
            })
            .take(limit.get())
            .collect()
    }
}
