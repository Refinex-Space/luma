use std::{path::Path, sync::Arc, time::Duration};

use futures::StreamExt;
use fuzzy_nucleo::{
    MaxResults, PathMatchOptions, StringMatchCandidate, StringMatchOptions, match_path_sets,
    match_strings, match_strings_async,
};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Window};
use language::{Anchor, Bias, Buffer, BufferSnapshot, Point, ToOffset, ToPoint};
use project::{
    Candidates, PathMatchCandidateSet, Project, ProjectPath, Symbol,
    lsp_store::SymbolLocation,
    search::{SearchQuery, SearchResult},
};
use util::{ResultExt, paths::PathExt};

use super::{Batch, Hit, SearchEverywhere, Tab, Target};
use crate::{
    FileSearchQuery, parse_file_search_query, project_path_for_search_match,
    should_hide_root_in_entry_path,
};
use project::symbol_index::{AnalysisVersions, SymbolMatch, SymbolQuery, can_navigate};

const ALL_LIMIT: usize = 32;
const TAB_LIMIT: usize = 300;
const SYMBOL_DELAY: Duration = Duration::from_millis(90);
const TEXT_DELAY: Duration = Duration::from_millis(150);

impl SearchEverywhere {
    pub(super) fn symbol_limit(&self) -> usize {
        if self.tab == Tab::All {
            ALL_LIMIT
        } else {
            TAB_LIMIT
        }
    }
    fn limit(&self) -> MaxResults {
        if self.tab == Tab::All {
            MaxResults::limit::<ALL_LIMIT>()
        } else {
            MaxResults::limit::<TAB_LIMIT>()
        }
    }

    pub(super) fn search_files(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        if query.is_empty() {
            self.hits = self
                .recent
                .iter()
                .enumerate()
                .filter_map(|(index, path)| {
                    let entry = project.entry_for_path(path, cx)?;
                    if !entry.is_file() || (entry.is_ignored && !self.filters.include_external) {
                        return None;
                    }
                    file_hit(project, path.clone(), vec![], (0, index), cx)
                })
                .collect();
            self.update_preview(window, cx);
            return;
        }

        let query = file_query(query);
        let path = query.path_query();
        if project.path_style(cx).is_absolute(Path::new(path))
            && let Some(path) = project.project_path_for_absolute_path(Path::new(path), cx)
            && project.entry_for_path(&path, cx).is_some_and(|entry| {
                entry.is_file() && (!entry.is_ignored || self.filters.include_external)
            })
        {
            self.hits
                .extend(file_hit(project, path, vec![], (0, 0), cx));
            self.update_preview(window, cx);
            return;
        }

        let store = project.worktree_store();
        let include_root_name = !should_hide_root_in_entry_path(&store, cx);
        let candidates = store
            .read(cx)
            .visible_worktrees_and_single_files(cx)
            .map(|tree| {
                let tree = tree.read(cx);
                PathMatchCandidateSet {
                    snapshot: tree.snapshot(),
                    include_root_name,
                    include_ignored: self.filters.include_external
                        || tree.root_entry().is_some_and(|entry| entry.is_ignored),
                    candidates: Candidates::Files,
                }
            })
            .collect::<Vec<_>>();
        let relative_to = self.active_path.as_ref().map(|path| path.path.clone());
        let cancelled = self.search.cancelled.clone();
        let max_results = self.limit();
        let path = path
            .strip_prefix("./")
            .or_else(|| path.strip_prefix(".\\"))
            .unwrap_or(path)
            .to_owned();
        self.search
            .tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                let matches = match_path_sets(
                    &candidates,
                    &path,
                    &relative_to,
                    PathMatchOptions {
                        max_results,
                        cancel_flag: Some(&cancelled),
                        ..Default::default()
                    },
                    cx.background_executor().clone(),
                )
                .await;
                this.update_in(cx, |this, window, cx| {
                    let hits = matches
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, matched)| {
                            let target = project_path_for_search_match(&this.project, &matched, cx);
                            let name = matched.path.file_name()?;
                            let name_start = matched
                                .path_prefix
                                .join(&matched.path)
                                .as_unix_str()
                                .len()
                                .saturating_sub(name.len());
                            let positions = matched
                                .positions
                                .into_iter()
                                .filter_map(|offset| offset.checked_sub(name_start))
                                .filter(|&offset| {
                                    offset < name.len() && name.is_char_boundary(offset)
                                })
                                .collect();
                            let recent = this.recent.contains(&target);
                            let quality = match_quality(name, &path);
                            file_hit(
                                this.project.read(cx),
                                target,
                                positions,
                                (quality + u8::from(!recent), index),
                                cx,
                            )
                        })
                        .collect();
                    this.receive(&cancelled, hits, Batch::Complete, window, cx);
                })
                .log_err();
            }));
    }

    pub(super) fn search_actions(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cancelled = self.search.cancelled.clone();
        let candidates = self.command_candidates.clone();
        let query = query.replace("::", ":").replace('_', " ");
        let max_results = if self.tab == Tab::All && !self.query.starts_with('/') {
            self.limit()
        } else {
            MaxResults::All
        };
        self.search
            .tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                let matches = match_strings_async(
                    &candidates,
                    &query,
                    StringMatchOptions {
                        max_results,
                        cancel_flag: Some(&cancelled),
                        ..Default::default()
                    },
                    cx.background_executor().clone(),
                )
                .await;
                this.update_in(cx, |this, window, cx| {
                    let hits = matches
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, matched)| {
                            let command = this.commands.get(matched.candidate_id)?;
                            let english = command
                                .name
                                .rsplit_once("  ")
                                .map_or(command.name.as_str(), |(_, english)| english);
                            let title = if ui::is_chinese() {
                                command.name.clone()
                            } else {
                                SharedString::from(english.to_owned())
                            };
                            let offset = command.name.len() - title.len();
                            let positions = matched
                                .positions
                                .into_iter()
                                .filter_map(|position| position.checked_sub(offset))
                                .collect();
                            let verb = english.split_once(": ").map_or(english, |(_, verb)| verb);
                            let rank = if query.is_empty() {
                                let recent = &this.history.read(cx).actions;
                                recent
                                    .iter()
                                    .position(|name| *name == command.action.name())
                                    .unwrap_or(recent.len() + index)
                            } else {
                                index
                            };
                            Some(Hit {
                                tab: Tab::Actions,
                                title,
                                detail: SharedString::default(),
                                location: command.action.name().into(),
                                target: Target::Action(matched.candidate_id),
                                positions,
                                rank: (3 + match_quality(verb, &query), rank),
                                symbol_score: 0.,
                            })
                        })
                        .collect();
                    this.receive(&cancelled, hits, Batch::Complete, window, cx);
                })
                .log_err();
            }));
    }

    pub(super) fn search_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.check_scope(cx) {
            return;
        }
        let enabled = |tab| {
            self.tab == tab || (self.tab == Tab::All && !self.filters.disabled.contains(&tab))
        };
        let all_symbols = self.tab == Tab::Symbols;
        let classes = enabled(Tab::Classes);
        let types = classes || all_symbols;
        let members = enabled(Tab::Symbols);
        let query = self.query.trim().to_owned();
        if (!types && !members)
            || (self.tab == Tab::All && (query.is_empty() || query.starts_with('/')))
        {
            return;
        }

        // A metadata change can invalidate LSP-only results while the
        // search UI remains open. Resubmit once on the new root snapshot,
        // never once per segment or on an ordinary editor repaint.
        if self
            .search
            .server_versions
            .as_ref()
            .is_none_or(|versions| !versions.matches(self.index.read(cx)))
        {
            self.search_servers(&query, classes, members, window, cx);
        }
        let index = self.index.read(cx);
        let snapshot = index.snapshot_with_documents(
            self.documents
                .values()
                .filter_map(|(buffer, _)| buffer.upgrade()),
            cx,
        );
        let versions = index.analysis_versions();
        let building = self.symbol_progress(cx).building;
        let include_ignored = self.include_external();
        let scope = self.scope().cloned();
        let allowed =
            project::symbol_index::navigation_scope(self.project.read(cx), include_ignored, cx);
        let cancelled = self.search.cancelled.clone();
        let limit = self.symbol_limit();
        self.search.index_changed = false;
        self.search.index_generation += 1;
        let generation = self.search.index_generation;
        self.search.index_pending = true;
        self.search.index_task = Some(cx.spawn_in(window, async move |this, cx| {
            let matches = cx
                .background_spawn({
                    let cancelled = cancelled.clone();
                    let query = query.clone();
                    async move {
                        snapshot.search(
                            SymbolQuery {
                                text: &query,
                                types,
                                members,
                                include_ignored,
                                limit,
                                excluded: &Default::default(),
                            },
                            &cancelled,
                            |path| {
                                scope.as_ref().is_none_or(|scope| scope.contains(path))
                                    && allowed(path)
                            },
                        )
                    }
                })
                .await;
            if this
                .update_in(cx, |this, window, cx| {
                    if !Arc::ptr_eq(&this.search.cancelled, &cancelled)
                        || this.search.index_generation != generation
                        || !this.check_scope(cx)
                    {
                        return;
                    }
                    let project = this.project.read(cx);
                    // A query can finish under different settings. Capture the
                    // current rules once for this synchronous update, instead of
                    // repeatedly walking the same settings for every ancestor.
                    let allowed =
                        project::symbol_index::navigation_scope(project, include_ignored, cx);
                    let (_, leaf) = SymbolQuery::parts(&query);
                    let hits = matches
                        .into_iter()
                        .enumerate()
                        .filter_map(|(ordinal, matched)| {
                            if !matched.is_current(project, cx)
                                || this
                                    .scope()
                                    .is_some_and(|scope| !scope.contains(&matched.symbol.path))
                                || !allowed(&matched.symbol.path)
                            {
                                return None;
                            }
                            let tab = if !all_symbols
                                && language::is_type_declaration(matched.symbol.kind)
                            {
                                Tab::Classes
                            } else {
                                Tab::Symbols
                            };
                            let rank = (
                                2 + SymbolQuery::name_quality(&matched.symbol.name, leaf),
                                ordinal,
                            );
                            indexed_hit(project, &versions, matched, rank, tab, cx)
                        })
                        .collect();
                    this.search.index_task.take();
                    let changed = std::mem::take(&mut this.search.index_changed);
                    this.search.index_pending = building || changed;
                    this.merge(hits, Batch::Index, window, cx);
                    if changed && Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                        this.search_index(window, cx);
                    }
                })
                .is_err()
            {
                return;
            }
        }));
        cx.notify();
    }

    fn search_servers(
        &mut self,
        query: &str,
        classes: bool,
        symbols: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.clone();
        let versions = self.index.read(cx).analysis_versions();
        self.search.server_versions = Some(versions.clone());
        // A shared server may still report files from a removed root on a
        // *new* request. Keep this boundary until the picker is dismissed.
        if project.read(cx).is_local() {
            Arc::make_mut(&mut self.known_roots).extend(
                project
                    .read(cx)
                    .visible_worktrees(cx)
                    .map(|tree| tree.read(cx).abs_path()),
            );
        }
        let known_roots = self.known_roots.clone();
        let include_external = self.include_external();
        let scope = self.scope().cloned();
        let cancelled = self.search.cancelled.clone();
        let query = query.to_owned();
        let all_symbols = self.tab == Tab::Symbols;
        let members = symbols;
        self.search.server_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SYMBOL_DELAY).await;
            let symbols = project
                .update(cx, |project, cx| project.symbols(&query, cx))
                .await;
            let symbols = match symbols {
                Ok(symbols) => symbols,
                Err(error) => {
                    this.update_in(cx, |this, window, cx| {
                        if Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                            this.search.server_task.take();
                            this.error = Some(error.to_string().into());
                            this.receive(&cancelled, vec![], Batch::Server, window, cx);
                        }
                    })
                    .log_err();
                    return;
                }
            };
            let (qualifier, leaf) = SymbolQuery::parts(&query);
            let hits = project.read_with(cx, |project, cx| {
                if scope
                    .as_ref()
                    .is_some_and(|scope| !scope.current(project, cx))
                {
                    return Vec::new();
                }
                symbols
                    .into_iter()
                    .filter_map(|symbol| {
                        if scope.as_ref().is_some_and(|scope| !scope.accepts(&symbol)) {
                            return None;
                        }
                        let is_type = language::is_type_declaration(symbol.kind);
                        let tab = if is_type && classes {
                            Tab::Classes
                        } else if all_symbols || (members && !is_type) {
                            Tab::Symbols
                        } else {
                            return None;
                        };
                        if let SymbolLocation::InProject(path) = &symbol.path {
                            if project
                                .get_open_buffer(path, cx)
                                .is_some_and(|buffer| buffer.read(cx).is_dirty())
                            {
                                return None;
                            }
                            if let Some(container) = symbol.container_name.as_deref()
                                && !SymbolQuery::matches_container(qualifier, container, &path.path)
                            {
                                return None;
                            }
                        }
                        if super::was_project_file(&symbol, &known_roots, project, cx) {
                            return None;
                        }
                        language_hit(project, &versions, symbol, tab, include_external, cx)
                    })
                    .collect()
            });
            let filter = leaf.to_owned();
            let matches = cx
                .background_spawn({
                    let cancelled = cancelled.clone();
                    async move { match_symbol_hits(hits, &filter, &cancelled) }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                    this.search.server_task.take();
                    this.receive(&cancelled, matches, Batch::Server, window, cx);
                }
            })
            .log_err();
        }));
    }

    pub(super) fn search_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text_tab = self.tab == Tab::Text;
        let whole_word = text_tab && self.filters.whole_word;
        let case_sensitive = text_tab && self.filters.case_sensitive;
        let include_ignored = self.filters.include_external;
        let query = if text_tab && self.filters.regex {
            SearchQuery::regex(
                &self.query,
                whole_word,
                case_sensitive,
                include_ignored,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
        } else {
            SearchQuery::text(
                &self.query,
                whole_word,
                case_sensitive,
                include_ignored,
                Default::default(),
                Default::default(),
                false,
                None,
            )
        };
        let query = match query {
            Ok(query) => query,
            Err(error) => {
                self.error = Some(error.to_string().into());
                return;
            }
        };
        let limit = if self.tab == Tab::All {
            ALL_LIMIT
        } else {
            TAB_LIMIT
        };
        let cancelled = self.search.cancelled.clone();
        let project = self.project.clone();
        self.search
            .tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(TEXT_DELAY).await;
                let search = project.update(cx, |project, cx| project.search(query, cx));
                let mut results = std::pin::pin!(search.rx.clone().ready_chunks(16));
                let mut count = 0;
                let mut truncated = false;
                while let Some(batch) = results.next().await {
                    let hits = project.read_with(cx, |project, cx| {
                        let mut hits = Vec::new();
                        for item in batch {
                            match item {
                                SearchResult::Buffer { buffer, ranges } => {
                                    let Some(path) = buffer_path(&buffer, cx) else {
                                        continue;
                                    };
                                    let Some(location) = location(project, &path, cx) else {
                                        continue;
                                    };
                                    let snapshot = buffer.read(cx).snapshot();
                                    for range in ranges {
                                        if count == limit {
                                            truncated = true;
                                            break;
                                        }
                                        hits.push(text_hit(
                                            &buffer, &snapshot, &path, &location, range, count,
                                        ));
                                        count += 1;
                                    }
                                }
                                SearchResult::LimitReached => truncated = true,
                                SearchResult::Searching | SearchResult::WaitingForScan => {}
                            }
                            if truncated {
                                break;
                            }
                        }
                        hits
                    });
                    if !hits.is_empty()
                        && this
                            .update_in(cx, |this, window, cx| {
                                this.receive(&cancelled, hits, Batch::Text, window, cx);
                            })
                            .is_err()
                    {
                        return;
                    }
                    if truncated {
                        break;
                    }
                }
                this.update_in(cx, |this, window, cx| {
                    if Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                        this.truncated = truncated || search.incomplete();
                        this.receive(&cancelled, Vec::new(), Batch::Complete, window, cx);
                    }
                })
                .log_err();
            }));
    }
}

pub(super) fn file_query(query: &str) -> FileSearchQuery {
    if let Some((path, line)) = query.trim().rsplit_once("#L") {
        let line = line.replace("-L", "-");
        if !line.is_empty() && line.chars().all(|ch| ch.is_ascii_digit() || ch == '-') {
            return parse_file_search_query(&format!("{path}:{line}"));
        }
    }
    parse_file_search_query(query)
}

fn file_hit(
    project: &Project,
    path: ProjectPath,
    positions: Vec<usize>,
    rank: (u8, usize),
    cx: &App,
) -> Option<Hit> {
    let tree = project.worktree_for_id(path.worktree_id, cx)?;
    let name = path
        .path
        .file_name()
        .unwrap_or_else(|| tree.read(cx).root_name_str());
    let parent = path
        .path
        .parent()
        .filter(|path| !path.is_empty())
        .map(|parent| parent.display(project.path_style(cx)).into_owned())
        .unwrap_or_else(|| ".".to_owned());
    Some(Hit {
        tab: Tab::Files,
        title: name.to_owned().into(),
        detail: parent.into(),
        location: location(project, &path, cx)?.into(),
        positions,
        target: Target::File(path),
        rank,
        symbol_score: 0.,
    })
}

fn match_quality(title: &str, query: &str) -> u8 {
    if title.eq_ignore_ascii_case(query) {
        0
    } else if title
        .get(..query.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(query))
    {
        3
    } else {
        6
    }
}

fn location(project: &Project, path: &ProjectPath, cx: &App) -> Option<String> {
    Some(
        project
            .absolute_path(path, cx)?
            .compact()
            .to_string_lossy()
            .into_owned(),
    )
}

fn buffer_path(buffer: &Entity<Buffer>, cx: &App) -> Option<ProjectPath> {
    let file = buffer.read(cx).file()?;
    Some(ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    })
}

fn indexed_hit(
    project: &Project,
    versions: &AnalysisVersions,
    mut matched: SymbolMatch,
    rank: (u8, usize),
    tab: Tab,
    cx: &App,
) -> Option<Hit> {
    let symbol_score = matched.score();
    let symbol = &matched.symbol;
    if !versions.is_current(symbol.path.worktree_id, project, cx) {
        return None;
    }
    let path = symbol.path.path.display(project.path_style(cx));
    let line = symbol.point.row.saturating_add(1);
    let column = symbol.point.column.saturating_add(1);
    let detail = if symbol.container.is_empty() {
        format!("{path}:{line}:{column}")
    } else {
        format!("{}  ·  {path}:{line}:{column}", symbol.container)
    };
    let location = format!("{}:{line}", location(project, &symbol.path, cx)?);
    Some(Hit {
        tab,
        title: symbol.name.clone(),
        detail: detail.into(),
        location: location.into(),
        positions: std::mem::take(&mut matched.positions),
        target: Target::Indexed(Arc::new(matched), versions.clone()),
        rank,
        symbol_score,
    })
}

fn language_hit(
    project: &Project,
    versions: &AnalysisVersions,
    symbol: Symbol,
    tab: Tab,
    include_external: bool,
    cx: &App,
) -> Option<Hit> {
    if !versions.is_current_symbol(&symbol, project, cx) {
        return None;
    }
    let (detail, location) = match &symbol.path {
        SymbolLocation::InProject(path) => {
            if !can_navigate(project, path, include_external, cx) {
                return None;
            }
            (
                path.path.display(project.path_style(cx)).into_owned(),
                location(project, path, cx)?,
            )
        }
        SymbolLocation::JavaClass { title, .. } if include_external => {
            (title.clone(), title.clone())
        }
        SymbolLocation::OutsideProject { abs_path, .. } if include_external => {
            let path = abs_path.compact().to_string_lossy().into_owned();
            (path.clone(), path)
        }
        _ => return None,
    };
    let revision = if let SymbolLocation::InProject(path) = &symbol.path {
        Some(Arc::new(project.entry_for_path(path, cx)?.clone()))
    } else {
        None
    };
    let line = symbol.range.start.0.row.saturating_add(1);
    let column = symbol.range.start.0.column.saturating_add(1);
    Some(Hit {
        tab,
        title: symbol.label.filter_text().to_owned().into(),
        detail: format!("{detail}:{line}:{column}").into(),
        location: format!("{location}:{line}").into(),
        positions: vec![],
        target: Target::Symbol(Arc::new(symbol), revision, versions.clone()),
        rank: (0, 0),
        symbol_score: 0.,
    })
}

fn match_symbol_hits(
    hits: Vec<Hit>,
    filter: &str,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Vec<Hit> {
    let candidates = hits
        .iter()
        .enumerate()
        .map(|(index, hit)| StringMatchCandidate::new(index, hit.title.clone()))
        .collect::<Vec<_>>();
    let mut hits = hits.into_iter().map(Some).collect::<Vec<_>>();
    let mut ranked = match_strings(
        &candidates,
        filter,
        StringMatchOptions {
            case: fuzzy_nucleo::Case::Ignore,
            cancel_flag: Some(cancelled),
            ..Default::default()
        },
    )
    .into_iter()
    .enumerate()
    .filter_map(|(index, matched)| {
        let mut hit = hits.get_mut(matched.candidate_id)?.take()?;
        hit.symbol_score = matched.score;
        hit.positions = matched.positions;
        hit.rank = (2 + SymbolQuery::name_quality(&hit.title, filter), index);
        Some(hit)
    })
    .collect::<Vec<_>>();
    ranked.sort_by(Hit::compare_symbols);
    ranked
}

#[cfg(test)]
#[test]
fn language_symbol_acronym_survives_the_matcher_limit() {
    let hits = (0..340)
        .map(|ordinal| format!("Abacus{ordinal}"))
        .chain(std::iter::once("AccountBalance".to_owned()))
        .enumerate()
        .map(|(ordinal, title)| Hit {
            tab: Tab::Classes,
            title: title.into(),
            detail: SharedString::default(),
            location: SharedString::default(),
            positions: Vec::new(),
            target: Target::Action(ordinal),
            rank: (0, 0),
            symbol_score: 0.,
        })
        .collect();
    let matched = match_symbol_hits(hits, "AB", &Default::default());
    assert!(
        matched
            .first()
            .is_some_and(|hit| hit.title == "AccountBalance")
    );
}

fn text_hit(
    buffer: &Entity<Buffer>,
    snapshot: &BufferSnapshot,
    path: &ProjectPath,
    location: &str,
    range: std::ops::Range<Anchor>,
    index: usize,
) -> Hit {
    let point = range.start.to_point(snapshot);
    let start = range.start.to_offset(snapshot);
    let end = range.end.to_offset(snapshot);
    // Limit work on a minified line, and keep the matching span inside the visible snippet.
    let left = snapshot.clip_offset(
        start
            .saturating_sub(48)
            .max(start.saturating_sub(point.column as usize)),
        Bias::Left,
    );
    let line_end = snapshot.point_to_offset(Point::new(point.row, snapshot.line_len(point.row)));
    let right = snapshot.clip_offset((start + 140).min(line_end), Bias::Right);
    let text = snapshot.text_for_range(left..right).collect::<String>();
    let leading = text
        .get(..start - left)
        .map_or(0, |prefix| prefix.len() - prefix.trim_start().len());
    let title = text.get(leading..).unwrap_or(&text);
    let positions = title
        .char_indices()
        .filter_map(|(offset, _)| {
            (start..end)
                .contains(&(left + leading + offset))
                .then_some(offset)
        })
        .collect();
    let line = point.row + 1;
    let column = point.column + 1;
    Hit {
        tab: Tab::Text,
        title: title.to_owned().into(),
        detail: format!("{}:{line}:{column}", path.path.as_unix_str()).into(),
        location: format!("{location}:{line}:{column}").into(),
        positions,
        target: Target::Buffer {
            buffer: buffer.clone(),
            range,
        },
        rank: (10, index),
        symbol_score: 0.,
    }
}
