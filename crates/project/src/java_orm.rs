//! Persistence declarations are resolved in the imported Java module graph.
//! Connection state is deliberately absent from this index.
mod loader;
pub(crate) use loader::supports_mapping;
mod query;
mod resolver;
#[cfg(test)]
mod tests;
mod xml;

use crate::{Project, WorktreeId, java_project::JavaProjectSnapshot};
use lsp::{LanguageServerId, Position, Range};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Entity,
    Attribute,
    Relation,
    Repository,
    Derived,
    Jpql,
    Native,
    Mapper,
    Statement,
    ResultMap,
    Parameter,
    Hibernate,
    Issue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Confirmed,
    Inferred,
    Ambiguous,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub path: PathBuf,
    pub module: String,
    pub range: Range,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub column: Option<String>,
    pub explicit: bool,
}

#[derive(Clone)]
pub struct Row {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pub sql: Option<String>,
    pub confidence: Confidence,
    pub primary: Site,
    pub targets: Vec<Site>,
    pub table: Option<Table>,
}

struct Origin {
    model: Weak<JavaProjectSnapshot>,
    tree: WorktreeId,
    server: LanguageServerId,
    files: BTreeMap<PathBuf, [u8; 32]>,
    generation: u64,
    cancel: Arc<std::sync::atomic::AtomicBool>,
}

pub struct OrmIndex {
    pub rows: Vec<Row>,
    pub incomplete: bool,
    pub module: String,
    origin: Option<Origin>,
    paths: BTreeMap<PathBuf, Vec<usize>>,
    search_text: Vec<String>,
    statements: BTreeMap<PathBuf, Vec<(Range, usize)>>,
}

impl std::fmt::Debug for OrmIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrmIndex")
            .field("rows", &self.rows.len())
            .field("incomplete", &self.incomplete)
            .finish_non_exhaustive()
    }
}

impl OrmIndex {
    fn new(module: String, rows: Vec<Row>, incomplete: bool, origin: Option<Origin>) -> Self {
        let mut paths = BTreeMap::<PathBuf, Vec<usize>>::new();
        let mut search_text = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            let mut words = format!(
                "{} {} {} {}",
                row.title,
                row.detail,
                row.primary.module,
                row.primary
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            );
            if let Some(sql) = &row.sql {
                words.push(' ');
                words.push_str(sql);
            }
            if let Some(table) = &row.table {
                words.push(' ');
                words.push_str(&table.name);
                if let Some(column) = &table.column {
                    words.push(' ');
                    words.push_str(column);
                }
            }
            for site in std::iter::once(&row.primary).chain(&row.targets) {
                let entries = paths.entry(site.path.clone()).or_default();
                if entries.last() != Some(&index) {
                    entries.push(index);
                }
            }
            search_text.push(words.to_lowercase());
        }
        Self {
            module,
            rows,
            incomplete,
            origin,
            paths,
            search_text,
            statements: BTreeMap::new(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(rows: Vec<Row>) -> Arc<Self> {
        Arc::new(Self::new("example".into(), rows, false, None))
    }

    pub fn search(&self, query: &str, kind: Option<Kind>) -> Vec<usize> {
        let query = query.to_lowercase();
        let parts = query.split_whitespace().take(16).collect::<Vec<_>>();
        self.rows
            .iter()
            .zip(&self.search_text)
            .enumerate()
            .filter_map(|(id, (row, text))| {
                (kind.is_none_or(|k| k == row.kind) && parts.iter().all(|part| text.contains(part)))
                    .then_some(id)
            })
            .collect()
    }

    pub fn at(&self, path: &Path, position: Position) -> Vec<usize> {
        let mut matches = Vec::new();
        for &id in self.paths.get(path).into_iter().flatten() {
            let Some(row) = self.rows.get(id) else {
                continue;
            };
            let score = std::iter::once(&row.primary)
                .chain(&row.targets)
                .filter(|site| site.contains(path, position))
                .map(|site| {
                    (
                        site.range.end.line.saturating_sub(site.range.start.line),
                        site.range
                            .end
                            .character
                            .saturating_sub(site.range.start.character),
                        site != &row.primary,
                        row.kind == Kind::Parameter,
                    )
                })
                .min();
            if let Some(score) = score {
                matches.push((score, id));
            }
        }
        if matches.is_empty() {
            return self
                .statements
                .get(path)
                .into_iter()
                .flatten()
                .filter(|(range, _)| range.start <= position && position < range.end)
                .map(|(_, id)| *id)
                .collect();
        }
        matches.sort_unstable();
        matches.into_iter().map(|(_, id)| id).collect()
    }

    pub fn counterparts(&self, path: &Path, position: Position) -> Vec<Site> {
        let mut found = Vec::new();
        if self.incomplete {
            return Vec::new();
        }
        let hits = self.at(path, position);
        let statement = hits.iter().any(|id| {
            self.rows
                .get(*id)
                .is_some_and(|r| r.kind == Kind::Statement)
        });
        for id in hits {
            let Some(row) = self.rows.get(id) else {
                continue;
            };
            if statement && row.kind != Kind::Statement {
                continue;
            }
            if matches!(
                row.confidence,
                Confidence::Ambiguous | Confidence::Unresolved
            ) {
                continue;
            }
            if row.primary.contains(path, position)
                || (row.primary.path == path
                    && !row.targets.iter().any(|site| site.contains(path, position)))
            {
                for target in &row.targets {
                    if !target.contains(path, position) && !found.contains(target) {
                        found.push(target.clone());
                    }
                }
            } else if !found.contains(&row.primary) {
                found.push(row.primary.clone());
            }
        }
        found
    }

    // An XML resultMap reference has a precise hit of its own. `at` deliberately
    // hides its enclosing statement in that case, but the impact query needs both.
    pub(crate) fn enclosing_statement(&self, site: &Site) -> Option<usize> {
        let statements = self.statements.get(&site.path)?;
        let end = statements.partition_point(|(range, _)| range.start <= site.range.start);
        let (range, id) = statements.get(end.checked_sub(1)?)?;
        (site.range.start < range.end && site.range.end <= range.end).then_some(*id)
    }
}

impl Site {
    fn contains(&self, path: &Path, position: Position) -> bool {
        self.path == path && self.range.start <= position && position < self.range.end
    }
}

struct Request {
    server: LanguageServerId,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    loading_directories: bool,
}
impl Drop for Request {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Consumer {
    Explorer,
    Related,
    JavaContext,
}

struct Compilation {
    tree: WorktreeId,
    server: LanguageServerId,
    model: Weak<JavaProjectSnapshot>,
    reader: Arc<loader::Reader>,
}

// The compiler result has no navigation authority. Every new query resolves
// fresh locations and cancellation handles, even when the Java input matches.
#[derive(Default)]
pub(crate) struct State {
    requests: BTreeMap<(WorktreeId, Consumer), Request>,
    compilation: Option<Compilation>,
}

impl State {
    pub(crate) fn active(&self, tree: WorktreeId) -> bool {
        self.requests
            .iter()
            .any(|(&(root, _), request)| tree == root && !request.loading_directories)
    }

    pub(crate) fn invalidate(&mut self, tree: WorktreeId) {
        self.requests.retain(|&(root, _), _| tree != root);
    }

    pub(crate) fn remove(&mut self, tree: WorktreeId) {
        self.invalidate(tree);
        if self
            .compilation
            .as_ref()
            .is_some_and(|input| input.tree == tree)
        {
            self.compilation = None;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.requests.clear();
        self.compilation = None;
    }

    pub(crate) fn remove_server(&mut self, id: LanguageServerId) {
        self.requests.retain(|_, request| request.server != id);
        if self
            .compilation
            .as_ref()
            .is_some_and(|input| input.server == id)
        {
            self.compilation = None;
        }
    }
}

#[derive(serde::Deserialize)]
struct Reply {
    types: Vec<JavaType>,
    omitted: usize,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct JavaType {
    id: usize,
    name: String,
    kind: String,
    range: Range,
    entity: Option<String>,
    table: Option<String>,
    explicit_table: bool,
    schema: Option<String>,
    catalog: Option<String>,
    repository: Option<String>,
    mapper: bool,
    properties: Vec<Property>,
    methods: Vec<Method>,
    uncertain: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Property {
    name: String,
    ty: String,
    access: String,
    column: Option<String>,
    explicit_column: bool,
    id: bool,
    generated: Option<String>,
    relation: Option<String>,
    target: Option<String>,
    join_column: Option<String>,
    mapped_by: Option<String>,
    source: Option<usize>,
    range: Range,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Method {
    name: String,
    ty: String,
    params: Vec<String>,
    param_types: Vec<String>,
    query: Option<String>,
    native_query: bool,
    sql: Option<String>,
    statement: Option<String>,
    range: Range,
    source: Option<usize>,
}

struct File {
    path: PathBuf,
    module: PathBuf,
    name: String,
    test: bool,
    lines: Vec<u32>,
}
impl File {
    fn site(&self, range: Range) -> Option<Site> {
        if range.end < range.start
            || [range.start, range.end].iter().any(|pos| {
                self.lines
                    .get(pos.line as usize)
                    .is_none_or(|width| pos.character > *width)
            })
        {
            return None;
        }
        Some(Site {
            path: self.path.clone(),
            module: self.name.clone(),
            range,
        })
    }
}

pub(crate) fn supported(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "xml" || ext == "java")
}

#[cfg(test)]
mod context_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn context_and_explorer_cancel_independently_until_the_tree_changes() {
        let tree = WorktreeId::from_usize(1);
        let mut state = State::default();
        let mut begin = |consumer| {
            let cancel = Arc::new(AtomicBool::new(false));
            state.requests.insert(
                (tree, consumer),
                Request {
                    cancel: cancel.clone(),
                    server: LanguageServerId(4),
                    loading_directories: false,
                },
            );
            cancel
        };
        let explorer = begin(Consumer::Explorer);
        let previous = begin(Consumer::Related);
        let related = begin(Consumer::Related);
        let older = begin(Consumer::JavaContext);
        let current = begin(Consumer::JavaContext);
        assert!(older.load(Ordering::Acquire));
        assert!(previous.load(Ordering::Acquire));
        assert!(!explorer.load(Ordering::Acquire));
        assert!(!related.load(Ordering::Acquire));
        assert!(!current.load(Ordering::Acquire));
        assert!(state.active(tree));
        state.remove(tree);
        assert!(explorer.load(Ordering::Acquire));
        assert!(related.load(Ordering::Acquire));
        assert!(current.load(Ordering::Acquire));
        assert!(!state.active(tree));
    }

    #[test]
    fn xml_reference_has_to_be_inside_a_single_statement() {
        let mut index = OrmIndex::new("sample".into(), Vec::new(), false, None);
        let range = |from, to| Range::new(Position::new(from, 0), Position::new(to, 0));
        let site = |from, to| Site {
            path: "Mapper.xml".into(),
            range: range(from, to),
            module: "sample".into(),
        };
        index.statements.insert(
            "Mapper.xml".into(),
            vec![(range(5, 9), 1), (range(10, 15), 2)],
        );
        assert_eq!(index.enclosing_statement(&site(1, 3)), None);
        assert_eq!(index.enclosing_statement(&site(6, 7)), Some(1));
        assert_eq!(index.enclosing_statement(&site(9, 10)), None);
        assert_eq!(index.enclosing_statement(&site(8, 12)), None);
        assert_eq!(index.enclosing_statement(&site(10, 15)), Some(2));
    }
}
