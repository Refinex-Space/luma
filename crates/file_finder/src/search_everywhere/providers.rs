use std::{path::Path, sync::Arc, time::Duration};

use futures::StreamExt;
use fuzzy_nucleo::{
    MaxResults, PathMatchOptions, StringMatchCandidate, StringMatchOptions, match_path_sets,
    match_strings, match_strings_async,
};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Window};
use language::{Anchor, Bias, Buffer, BufferSnapshot, Point, SymbolKind, ToOffset, ToPoint};
use project::{
    Candidates, PathMatchCandidateSet, Project, ProjectPath, Symbol,
    lsp_store::SymbolLocation,
    search::{SearchQuery, SearchResult},
};
use util::{ResultExt, paths::PathExt};

use super::{Hit, SearchEverywhere, Tab, Target};
use crate::{
    FileSearchQuery, parse_file_search_query, project_path_for_search_match,
    should_hide_root_in_entry_path,
};

const ALL_LIMIT: usize = 32;
const TAB_LIMIT: usize = 300;
const SYMBOL_DELAY: Duration = Duration::from_millis(90);
const TEXT_DELAY: Duration = Duration::from_millis(150);

impl SearchEverywhere {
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
                    this.receive(&cancelled, hits, true, window, cx);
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
                            Some(Hit {
                                tab: Tab::Actions,
                                title,
                                detail: SharedString::default(),
                                location: command.action.name().into(),
                                target: Target::Action(matched.candidate_id),
                                positions,
                                rank: (3 + match_quality(verb, &query), index),
                            })
                        })
                        .collect();
                    this.receive(&cancelled, hits, true, window, cx);
                })
                .log_err();
            }));
    }

    pub(super) fn search_symbols(
        &mut self,
        query: &str,
        classes: bool,
        symbols: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.clone();
        let include_external = self.filters.include_external;
        let cancelled = self.search.cancelled.clone();
        let max_results = self.limit();
        let query = query.to_owned();
        let filter = query.rsplit("::").next().unwrap_or(&query).to_owned();
        let all_symbols = self.tab == Tab::Symbols;
        let category = move |is_type| {
            if is_type && classes {
                Some(Tab::Classes)
            } else if all_symbols || (symbols && !is_type) {
                Some(Tab::Symbols)
            } else {
                None
            }
        };

        // Parser outlines are available without any running language server. Only inspect
        // real editor buffers, not transient buffers loaded by a project text search.
        if !self.buffers.is_empty() {
            let snapshots = self
                .buffers
                .iter()
                .filter_map(|buffer| {
                    let path = buffer_path(buffer, cx)?;
                    if !include_external && !in_project(project.read(cx), &path, cx) {
                        return None;
                    }
                    let location = location(project.read(cx), &path, cx)?;
                    Some((buffer.clone(), buffer.read(cx).snapshot(), path, location))
                })
                .collect::<Vec<_>>();
            let filter = filter.clone();
            let cancelled = cancelled.clone();
            self.search
                .tasks
                .push(cx.spawn_in(window, async move |this, cx| {
                    let outline = cx
                        .background_spawn({
                            let cancelled = cancelled.clone();
                            async move {
                                let mut hits = Vec::new();
                                for (buffer, snapshot, path, location) in snapshots {
                                    if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                        break;
                                    }
                                    collect_outline(
                                        &mut hits, &snapshot, &buffer, &path, &location, category,
                                    );
                                }
                                match_symbol_hits(hits, &filter, max_results, &cancelled)
                            }
                        })
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.receive(&cancelled, outline, true, window, cx)
                    })
                    .log_err();
                }));
        }

        self.search
            .tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(SYMBOL_DELAY).await;
                let symbols = project
                    .update(cx, |project, cx| project.symbols(&query, cx))
                    .await;
                let symbols = match symbols {
                    Ok(symbols) => symbols,
                    Err(error) => {
                        this.update_in(cx, |this, window, cx| {
                            if Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                                this.error = Some(error.to_string().into());
                                this.receive(&cancelled, vec![], true, window, cx);
                            }
                        })
                        .log_err();
                        return;
                    }
                };
                let hits = project.read_with(cx, |project, cx| {
                    symbols
                        .into_iter()
                        .filter_map(|symbol| {
                            let tab = category(is_type_symbol(symbol.kind))?;
                            language_hit(project, symbol, tab, include_external, cx)
                        })
                        .collect()
                });
                let matches = cx
                    .background_spawn({
                        let cancelled = cancelled.clone();
                        async move { match_symbol_hits(hits, &filter, max_results, &cancelled) }
                    })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    this.receive(&cancelled, matches, true, window, cx)
                })
                .log_err();
            }));
    }

    pub(super) fn search_text(
        &mut self,
        text: bool,
        classes: bool,
        symbols: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        let max_results = self.limit();
        let filter = self.query.trim().to_owned();
        let all_symbols = self.tab == Tab::Symbols;
        let opened = self
            .buffers
            .iter()
            .map(|buffer| buffer.entity_id())
            .collect::<collections::HashSet<_>>();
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
                let mut symbol_count = 0;
                let mut inspected = 0;
                while let Some(batch) = results.next().await {
                    let mut outlines = Vec::new();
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
                                    if (classes || symbols) && !opened.contains(&buffer.entity_id())
                                    {
                                        outlines.push((
                                            buffer.clone(),
                                            path.clone(),
                                            location.clone(),
                                        ));
                                    }
                                    if !text {
                                        continue;
                                    }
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
                                this.receive(&cancelled, hits, false, window, cx);
                            })
                            .is_err()
                    {
                        return;
                    }
                    // Without a server, use the same candidate stream as text search.
                    // A mention only becomes a symbol when the parser finds a declaration.
                    if !outlines.is_empty() {
                        let mut snapshots = Vec::new();
                        for (buffer, path, location) in outlines {
                            if inspected >= TAB_LIMIT {
                                truncated = true;
                                break;
                            }
                            inspected += 1;
                            buffer
                                .read_with(cx, |buffer, _| buffer.parsing_idle())
                                .await;
                            let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
                            snapshots.push((buffer, path, location, snapshot));
                        }
                        let mut hits = cx
                            .background_spawn({
                                let cancelled = cancelled.clone();
                                let filter = filter.clone();
                                async move {
                                    let mut hits = Vec::new();
                                    for (buffer, path, location, snapshot) in snapshots {
                                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                            break;
                                        }
                                        collect_outline(
                                            &mut hits,
                                            &snapshot,
                                            &buffer,
                                            &path,
                                            &location,
                                            |is_type| {
                                                if is_type && classes {
                                                    Some(Tab::Classes)
                                                } else if all_symbols || (symbols && !is_type) {
                                                    Some(Tab::Symbols)
                                                } else {
                                                    None
                                                }
                                            },
                                        );
                                    }
                                    match_symbol_hits(hits, &filter, max_results, &cancelled)
                                }
                            })
                            .await;
                        hits.truncate(limit - symbol_count);
                        symbol_count += hits.len();
                        if !hits.is_empty()
                            && this
                                .update_in(cx, |this, window, cx| {
                                    this.receive(&cancelled, hits, false, window, cx);
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    if truncated || symbol_count == limit {
                        break;
                    }
                }
                this.update_in(cx, |this, window, cx| {
                    if Arc::ptr_eq(&this.search.cancelled, &cancelled) {
                        this.truncated = truncated || search.incomplete();
                        this.receive(&cancelled, Vec::new(), true, window, cx);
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

fn in_project(project: &Project, path: &ProjectPath, cx: &App) -> bool {
    project
        .worktree_for_id(path.worktree_id, cx)
        .is_some_and(|tree| tree.read(cx).is_visible())
        && project
            .entry_for_path(path, cx)
            .is_some_and(|entry| !entry.is_ignored)
}

fn collect_outline(
    hits: &mut Vec<Hit>,
    snapshot: &BufferSnapshot,
    buffer: &Entity<Buffer>,
    path: &ProjectPath,
    location: &str,
    category: impl Fn(bool) -> Option<Tab>,
) {
    for item in snapshot.outline(None).items {
        let Some(range) = item.name_ranges.first() else {
            continue;
        };
        let Some(name) = item.text.get(range.clone()) else {
            continue;
        };
        let node = snapshot.syntax_ancestor(item.selection_range.clone());
        let is_type = node.is_some_and(|node| is_type_declaration(node.kind()));
        let Some(tab) = category(is_type) else {
            continue;
        };
        let line = item.selection_range.start.to_point(snapshot).row + 1;
        hits.push(Hit {
            tab,
            title: name.to_owned().into(),
            detail: format!("{}:{line}", path.path.as_unix_str()).into(),
            location: format!("{location}:{line}").into(),
            positions: Vec::new(),
            target: Target::Buffer {
                buffer: buffer.clone(),
                range: item.selection_range,
            },
            rank: (0, 0),
        });
    }
}

fn is_type_symbol(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Struct | SymbolKind::Enum
    )
}

fn is_type_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration"
            | "class_definition"
            | "class_specifier"
            | "class"
            | "struct_declaration"
            | "struct_item"
            | "struct_specifier"
            | "struct_definition"
            | "interface_declaration"
            | "interface_definition"
            | "trait_item"
            | "trait_declaration"
            | "enum_declaration"
            | "enum_item"
            | "enum_specifier"
            | "record_declaration"
            | "annotation_type_declaration"
            | "object_declaration"
            | "union_item"
    )
}

fn language_hit(
    project: &Project,
    symbol: Symbol,
    tab: Tab,
    include_external: bool,
    cx: &App,
) -> Option<Hit> {
    let (detail, location) = match &symbol.path {
        SymbolLocation::InProject(path) => {
            if !include_external && !in_project(project, path, cx) {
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
    let line = symbol.range.start.0.row + 1;
    Some(Hit {
        tab,
        title: symbol.label.filter_text().to_owned().into(),
        detail: format!("{detail}:{line}").into(),
        location: format!("{location}:{line}").into(),
        positions: vec![],
        target: Target::Symbol(Arc::new(symbol)),
        rank: (0, 0),
    })
}

fn match_symbol_hits(
    hits: Vec<Hit>,
    filter: &str,
    max_results: MaxResults,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Vec<Hit> {
    let candidates = hits
        .iter()
        .enumerate()
        .map(|(index, hit)| StringMatchCandidate::new(index, hit.title.clone()))
        .collect::<Vec<_>>();
    let mut hits = hits.into_iter().map(Some).collect::<Vec<_>>();
    match_strings(
        &candidates,
        filter,
        StringMatchOptions {
            max_results,
            cancel_flag: Some(cancelled),
            ..Default::default()
        },
    )
    .into_iter()
    .enumerate()
    .filter_map(|(index, matched)| {
        let mut hit = hits.get_mut(matched.candidate_id)?.take()?;
        hit.positions = matched.positions;
        hit.rank = (2 + match_quality(&hit.title, filter), index);
        Some(hit)
    })
    .collect()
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
    }
}
