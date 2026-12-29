use super::*;
use crate::message_editor::context::{symbol_scope, unavailable};
use anyhow::ensure;
use futures::future::{self, Either};
use fuzzy_nucleo::{Case, StringMatchCandidate, StringMatchOptions, StringMatcher};
use project::symbol_index::{self, AnalysisVersions, RootIndexState, SymbolIndex, SymbolQuery};
use project::{Symbol, lsp_store::SymbolLocation};
use std::{ops::RangeInclusive, sync::atomic::Ordering, time::Duration};

const RESULT_LIMIT: usize = 100;
const WAIT_FOR_PROVIDER: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(crate) struct SymbolMatch {
    index: Entity<SymbolIndex>,
    versions: AnalysisVersions,
    path: ProjectPath,
    source: Source,
    pub(super) show_column: bool,
}

#[derive(Clone)]
enum Source {
    Local(symbol_index::SymbolMatch),
    Server(Arc<Symbol>, Arc<ServerOrigin>),
}

struct ServerOrigin {
    entry: project::Entry,
    language: Option<language::LanguageId>,
    opened: Option<(gpui::EntityId, clock::Global)>,
}

impl ServerOrigin {
    fn is_current(&self, path: &ProjectPath, project: &Project, cx: &App) -> bool {
        if project.entry_for_path(path, cx) != Some(&self.entry) {
            return false;
        }
        let Some(handle) = project.get_open_buffer(path, cx) else {
            return self.opened.is_none();
        };
        let buffer = handle.read(cx);
        !buffer.is_dirty()
            && !buffer.has_conflict()
            && self.opened.as_ref().is_none_or(|(id, version)| {
                handle.entity_id() == *id && &buffer.version() == version
            })
            && self.same_language(buffer.language())
    }

    fn same_language(&self, language: Option<&Arc<language::Language>>) -> bool {
        // A registered parser at request time must not silently turn into
        // an unverified plain-text lookup when the destination opens.
        let actual = language.map(|language| language.id());
        (self.opened.is_none() && self.language.is_none()) || self.language == actual
    }
}

impl SymbolMatch {
    pub(crate) fn name(&self) -> &str {
        match &self.source {
            Source::Local(found) => found.symbol.name.as_str(),
            Source::Server(symbol, _) => &symbol.name,
        }
    }

    pub(super) fn position(&self) -> text::PointUtf16 {
        match &self.source {
            Source::Local(found) => found.symbol.point,
            Source::Server(symbol, _) => symbol.range.start.0,
        }
    }

    pub(super) fn line_range(&self) -> RangeInclusive<u32> {
        match &self.source {
            Source::Local(found) => found.line_range.clone(),
            Source::Server(symbol, _) => {
                let start = symbol.range.start.0.row;
                let end = symbol.range.end.0;
                let after_line = u32::from(end.column == 0 && end.row > start);
                start..=end.row.saturating_sub(after_line)
            }
        }
    }

    pub(crate) fn path(&self) -> &ProjectPath {
        &self.path
    }

    pub(crate) fn is_current(&self, project: &Project, cx: &App) -> bool {
        symbol_scope(project, cx).is_some_and(|allowed| allowed(&self.path))
            && self.is_current_source(project, cx)
    }

    pub(super) fn is_current_source(&self, project: &Project, cx: &App) -> bool {
        self.versions.is_current(self.path.worktree_id, project, cx)
            && self
                .index
                .read(cx)
                .root_progress(self.path.worktree_id)
                .is_some_and(|root| root.state != RootIndexState::Cancelled)
            && symbol_index::can_inspect_source(project, &self.path, false, cx)
            && match &self.source {
                Source::Local(found) => found.is_current(project, cx),
                Source::Server(symbol, origin) => {
                    self.versions.is_current_symbol(symbol, project, cx)
                        && origin.is_current(&self.path, project, cx)
                        && project
                            .lsp_store()
                            .read(cx)
                            .language_server_for_id(symbol.source_language_server_id)
                            .is_some()
                }
            }
    }

    pub(crate) fn matches_uri(&self, uri: &MentionUri, project: &Project, cx: &App) -> bool {
        matches!(uri, MentionUri::Symbol { abs_path, name, line_range }
            if self.name() == name && self.line_range() == *line_range
                && project.absolute_path(&self.path, cx).as_ref() == Some(abs_path))
    }

    pub(crate) fn excerpt_range(
        &self,
        snapshot: &language::BufferSnapshot,
    ) -> Result<Range<usize>> {
        match &self.source {
            Source::Local(found) => found
                .excerpt_range(snapshot)?
                .ok_or_else(|| anyhow::anyhow!(unavailable())),
            Source::Server(symbol, origin) => {
                ensure!(
                    origin.same_language(snapshot.language())
                        && origin
                            .opened
                            .as_ref()
                            .is_none_or(|(_, version)| snapshot.version() == version),
                    unavailable()
                );
                let start = symbol.range.start.0;
                let end = symbol.range.end.0;
                ensure!(
                    start < end
                        && snapshot.clip_point_utf16(symbol.range.start, text::Bias::Left) == start
                        && snapshot.clip_point_utf16(symbol.range.end, text::Bias::Right) == end,
                    unavailable()
                );
                let requested = snapshot.point_to_offset(snapshot.point_utf16_to_point(start))
                    ..snapshot.point_to_offset(snapshot.point_utf16_to_point(end));
                let path = self.path.path.as_std_path();
                if language::supports_declarations(snapshot.language().map(AsRef::as_ref), path) {
                    // Coordinates from an old response can still fit in a
                    // replacement file. Require the precise name or item, so
                    // an enclosing class cannot stand in for one member.
                    let declarations = snapshot.shared_declarations(path)?;
                    ensure!(
                        declarations.iter().any(|item| {
                            item.name == symbol.name
                                && item.kind == symbol.kind
                                && (item.range == requested
                                    || item.item_range.as_ref() == Some(&requested))
                                && symbol.container_name.as_deref().is_none_or(|owner| {
                                    SymbolQuery::matches_container(
                                        owner,
                                        &item.container,
                                        &self.path.path,
                                    )
                                })
                        }),
                        unavailable()
                    );
                }
                Ok(requested)
            }
        }
    }
}

struct SymbolRequest {
    index: Entity<SymbolIndex>,
    versions: AnalysisVersions,
    query: String,
    cancelled: Arc<AtomicBool>,
}

impl SymbolRequest {
    fn rank(
        &self,
        server_candidates: Vec<(Symbol, Arc<ServerOrigin>)>,
        native: Vec<symbol_index::SymbolMatch>,
    ) -> Vec<SymbolMatch> {
        let (_, leaf) = SymbolQuery::parts(&self.query);
        let candidates = server_candidates
            .iter()
            .enumerate()
            .map(|(id, (symbol, _))| StringMatchCandidate::new(id, symbol.label.filter_text()))
            .collect::<Vec<_>>();
        let mut matcher = StringMatcher::new(
            leaf,
            StringMatchOptions {
                case: Case::Ignore,
                cancel_flag: Some(&self.cancelled),
                ..Default::default()
            },
        );
        // A provider can fill the entire menu with prefixes or duplicate
        // locations. Only apply the limit after merging and rechecking them.
        let mut servers = server_candidates.into_iter().map(Some).collect::<Vec<_>>();
        let mut ranked = Vec::with_capacity(native.len());
        if !matcher.visit_all_matches(&candidates, |matched| {
            let Some((symbol, origin)) =
                servers.get_mut(matched.candidate.id).and_then(Option::take)
            else {
                return;
            };
            let SymbolLocation::InProject(path) = &symbol.path else {
                return;
            };
            // Servers can return the enclosing item. A name in that range is
            // the same result, but two overloads on the same line are distinct.
            if native.iter().any(|hit| {
                hit.symbol.path == *path
                    && hit.symbol.name.as_str() == symbol.name
                    && symbol.range.start.0 <= hit.symbol.point
                    && hit.symbol.point < symbol.range.end.0
            }) {
                return;
            }
            ranked.push((
                SymbolQuery::name_quality(&symbol.name, leaf),
                matched.score,
                SymbolMatch {
                    show_column: false,
                    path: path.clone(),
                    source: Source::Server(Arc::new(symbol), origin),
                    index: self.index.clone(),
                    versions: self.versions.clone(),
                },
            ));
        }) {
            return Vec::new();
        }
        ranked.extend(native.into_iter().map(|found| {
            (
                SymbolQuery::name_quality(&found.symbol.name, leaf),
                found.score(),
                SymbolMatch {
                    show_column: false,
                    path: found.symbol.path.clone(),
                    source: Source::Local(found),
                    index: self.index.clone(),
                    versions: self.versions.clone(),
                },
            )
        }));
        ranked.sort_by(
            |(quality, score, left), (other_quality, other_score, right)| {
                quality
                    .cmp(other_quality)
                    .then_with(|| other_score.total_cmp(score))
                    .then_with(|| left.name().cmp(right.name()))
                    .then_with(|| left.path().cmp(right.path()))
                    .then_with(|| left.position().cmp(&right.position()))
            },
        );
        ranked.into_iter().map(|(_, _, found)| found).collect()
    }

    fn publish(&self, ranked: Vec<SymbolMatch>, project: &Project, cx: &App) -> Vec<SymbolMatch> {
        let Some(allowed) = symbol_scope(project, cx) else {
            return Vec::new();
        };
        let mut seen = collections::HashSet::default();
        let mut rows = collections::HashMap::default();
        let mut results = Vec::<SymbolMatch>::new();
        for mut found in ranked {
            if !allowed(&found.path) || !found.is_current_source(project, cx) {
                continue;
            }
            let position = found.position();
            let key = (found.path.clone(), found.name().to_owned(), position.row);
            if !seen.insert((key.clone(), position.column)) {
                continue;
            }
            if let Some(previous) = rows.insert(key, results.len()) {
                found.show_column = true;
                if let Some(sibling) = results.get_mut(previous) {
                    sibling.show_column = true;
                }
            }
            results.push(found);
            if results.len() == RESULT_LIMIT {
                break;
            }
        }
        results
    }
}

pub(crate) fn search_symbols(
    query: String,
    cancelled: Arc<AtomicBool>,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) -> Task<Vec<SymbolMatch>> {
    use futures::{StreamExt as _, channel::mpsc};

    let project = workspace.read(cx).project().clone();
    let Some(allowed) = symbol_scope(project.read(cx), cx) else {
        return Task::ready(Vec::new());
    };
    if cancelled.load(Ordering::Acquire) {
        return Task::ready(Vec::new());
    }
    let Some(root) = project.read(cx).visible_worktrees(cx).next() else {
        return Task::ready(Vec::new());
    };
    let tree = root.read(cx).snapshot();
    let index = SymbolIndex::shared(project.clone(), cx);
    index.read(cx).prioritize(&query);
    let versions = index.read(cx).analysis_versions();
    if !versions.is_current(tree.id(), project.read(cx), cx) {
        return Task::ready(Vec::new());
    }

    // Subscribe before taking the first snapshot. A segment may arrive while
    // the background matcher is working. Coalesce those publications and
    // never resubmit a language server query for a local index update.
    let (mut sender, mut events) = mpsc::channel(0);
    let listener = cx.observe(&index, move |_, _| {
        if let Err(error) = sender.try_send(())
            && error.is_disconnected()
        {
            log::trace!("symbol search ended");
        }
    });
    let opened = project
        .read(cx)
        .opened_buffers(cx)
        .into_iter()
        .filter_map(|handle| {
            let buffer = handle.read(cx);
            let path = ProjectPath::from_file(buffer.file()?.as_ref(), cx);
            (path.worktree_id == tree.id()).then(|| {
                (
                    path,
                    (
                        handle.entity_id(),
                        buffer.version(),
                        buffer.language().map(|language| language.id()),
                    ),
                )
            })
        })
        .collect::<collections::HashMap<_, _>>();
    let mut server = Some((
        project.update(cx, |project, cx| project.symbols(&query, cx)),
        cx.background_executor().timer(WAIT_FOR_PROVIDER),
    ));
    let workspace = workspace.downgrade();
    let request = Arc::new(SymbolRequest {
        query,
        index,
        versions,
        cancelled,
    });
    let allowed = Arc::new(allowed);
    cx.spawn(async move |cx| {
        let _listener = listener;
        while !request.cancelled.load(Ordering::Acquire) {
            let Some((snapshot, building)) = cx.update(|cx| {
                let workspace = workspace.upgrade()?;
                let owner = project.read(cx);
                if workspace.read(cx).project() != &project
                    || !request.versions.is_current(tree.id(), owner, cx)
                    || symbol_scope(owner, cx).is_none()
                {
                    return None;
                }
                let visible = workspace
                    .read(cx)
                    .items_of_type::<Editor>(cx)
                    .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton());
                let index = request.index.read(cx);
                let progress = index.root_progress(tree.id())?;
                Some((
                    index.snapshot_with_documents(visible, cx),
                    progress.progress.building,
                ))
            }) else {
                return Vec::new();
            };
            let local = cx
                .background_spawn({
                    let request = request.clone();
                    let allowed = allowed.clone();
                    async move {
                        snapshot.search_excerpts(
                            SymbolQuery {
                                text: &request.query,
                                types: true,
                                members: true,
                                include_ignored: false,
                                limit: RESULT_LIMIT,
                                excluded: &Default::default(),
                            },
                            &request.cancelled,
                            |path| allowed(path),
                        )
                    }
                })
                .await;
            if request.cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            // Start both providers together. A fast prefix match must not
            // discard a precise server result that is still within budget.
            let from_server = match server.take() {
                Some((task, timeout)) => match future::select(task, timeout).await {
                    Either::Left((result, _)) => result.log_err().unwrap_or_default(),
                    Either::Right(_) => Vec::new(),
                },
                None => Vec::new(),
            };
            if request.cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            let candidates = project.read_with(cx, |project, cx| {
                let (qualifier, _) = SymbolQuery::parts(&request.query);
                from_server
                    .into_iter()
                    .filter_map(|symbol| {
                        let SymbolLocation::InProject(path) = &symbol.path else {
                            return None;
                        };
                        if symbol.range.start.0 >= symbol.range.end.0
                            || symbol.range.end.0.row == u32::MAX
                            || !allowed(path)
                            || !request.versions.is_current_symbol(&symbol, project, cx)
                            || !symbol_index::can_inspect_source(project, path, false, cx)
                            || project.get_open_buffer(path, cx).is_some_and(|buffer| {
                                buffer.read(cx).is_dirty() || buffer.read(cx).has_conflict()
                            })
                            || symbol.container_name.as_deref().is_some_and(|container| {
                                !SymbolQuery::matches_container(qualifier, container, &path.path)
                            })
                        {
                            return None;
                        }
                        let entry = tree.entry_for_path(&path.path)?;
                        if project.entry_for_path(path, cx) != Some(entry) {
                            return None;
                        }
                        let (document, language) =
                            if let Some((id, version, language)) = opened.get(path) {
                                (Some((*id, version.clone())), *language)
                            } else {
                                (
                                    None,
                                    project
                                        .languages()
                                        .language_for_file_path(path.path.as_std_path()),
                                )
                            };
                        let origin = ServerOrigin {
                            entry: entry.clone(),
                            opened: document,
                            language,
                        };
                        origin
                            .is_current(path, project, cx)
                            .then(|| (symbol, Arc::new(origin)))
                    })
                    .collect::<Vec<_>>()
            });
            let ranked = cx
                .background_spawn({
                    let request = request.clone();
                    async move { request.rank(candidates, local) }
                })
                .await;
            if request.cancelled.load(Ordering::Acquire) {
                return Vec::new();
            }
            let results = project.read_with(cx, |project, cx| request.publish(ranked, project, cx));
            if !results.is_empty() || !building {
                return results;
            }
            // A timeout on an external provider says nothing about a missing
            // local declaration. Rematch only on publication. The timer only
            // lets a caller cancel an otherwise stalled read.
            loop {
                if request.cancelled.load(Ordering::Acquire) {
                    return Vec::new();
                }
                match future::select(
                    events.next(),
                    cx.background_executor().timer(Duration::from_millis(200)),
                )
                .await
                {
                    Either::Left((Some(()), _)) => break,
                    Either::Left((None, _)) => return Vec::new(),
                    Either::Right(_) => {}
                }
            }
        }
        Vec::new()
    })
}
