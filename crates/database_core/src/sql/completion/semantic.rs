use super::same_name;
use crate::{Engine, sql::language::Input};
use sqlparser::{
    ast::{
        AssignmentTarget, Expr, FromTable, Ident, JoinConstraint, JoinOperator, ObjectName, Query,
        Select, SelectItem, SetExpr, Statement, TableFactor, TableObject, TableWithJoins, Visit,
        Visitor,
    },
    keywords::Keyword,
    tokenizer::Token,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{ControlFlow, Range},
};

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SqlObject {
    Table(String),
    Column {
        table: String,
        name: String,
    },
    Routine(String),
    Local {
        name: String,
        definition: Range<usize>,
    },
}

#[derive(Debug, Clone)]
pub struct SqlOccurrence {
    pub range: Range<usize>,
    pub object: SqlObject,
}

#[derive(Debug, Clone)]
pub struct SqlProblem {
    pub range: Range<usize>,
    pub message: &'static str,
    pub name: String,
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SqlSymbols {
    pub tables: BTreeSet<String>,
    pub occurrences: Vec<SqlOccurrence>,
    scopes: Vec<Scope>,
    references: Vec<Reference>,
    declarations: Vec<(String, Range<usize>)>,
}

#[derive(Debug, Clone)]
struct Binding {
    alias: String,
    object: SqlObject,
    projection: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct Scope {
    outer: Option<usize>,
    subjects: Vec<Binding>,
    output_aliases: Vec<String>,
    unknown: bool,
    merged: bool,
}

#[derive(Debug, Clone)]
struct Reference {
    scope: usize,
    qualifier: Option<String>,
    qualifier_range: Option<Range<usize>>,
    name: String,
    range: Range<usize>,
}

fn single(name: &ObjectName) -> Option<&Ident> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    part.as_ident()
}

struct Index<'a> {
    engine: Engine,
    input: &'a Input,
    symbols: SqlSymbols,
    scopes: Vec<usize>,
    ctes: Vec<Vec<Binding>>,
    keep_for_order: Vec<bool>,
}

impl Index<'_> {
    fn name(&self, ident: &Ident) -> String {
        if self.engine == Engine::Postgres && ident.quote_style.is_none() {
            ident.value.to_ascii_lowercase()
        } else {
            ident.value.clone()
        }
    }

    fn range(&self, ident: &Ident) -> Range<usize> {
        self.input.offset(ident.span.start)..self.input.offset(ident.span.end)
    }

    fn record(&mut self, ident: &Ident, object: SqlObject) {
        let range = self.range(ident);
        if !range.is_empty() {
            self.symbols
                .occurrences
                .push(SqlOccurrence { range, object });
        }
    }

    fn projection(&self, query: &Query) -> Option<Vec<String>> {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return None;
        };
        select
            .projection
            .iter()
            .map(|item| {
                let ident = match item {
                    SelectItem::ExprWithAlias { alias, .. } => alias,
                    SelectItem::UnnamedExpr(Expr::Identifier(ident)) => ident,
                    SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts.last()?,
                    _ => return None,
                };
                Some(self.name(ident))
            })
            .collect()
    }

    fn local(&self, name: &Ident, query: &Query) -> Binding {
        let alias = self.name(name);
        Binding {
            object: SqlObject::Local {
                name: alias.clone(),
                definition: self.range(name),
            },
            alias,
            projection: self.projection(query),
        }
    }

    fn named(&mut self, name: &Ident, alias: Option<&Ident>) -> Binding {
        let table = self.name(name);
        let mut binding = if let Some(cte) = self
            .ctes
            .iter()
            .rev()
            .flatten()
            .find(|cte| same_name(self.engine, &cte.alias, &table))
        {
            cte.clone()
        } else {
            self.symbols.tables.insert(table.clone());
            self.symbols
                .declarations
                .push((table.clone(), self.range(name)));
            Binding {
                object: SqlObject::Table(table.clone()),
                alias: table,
                projection: None,
            }
        };
        self.record(name, binding.object.clone());
        if let Some(alias) = alias {
            binding.alias = self.name(alias);
            self.record(alias, binding.object.clone());
        }
        binding
    }

    fn factor(&mut self, table: &TableFactor, scope: &mut Scope) {
        let binding = match table {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } if alias.as_ref().is_none_or(|alias| alias.columns.is_empty()) => {
                single(name).map(|name| self.named(name, alias.as_ref().map(|alias| &alias.name)))
            }
            TableFactor::Derived {
                subquery,
                alias: Some(alias),
                ..
            } => {
                let mut binding = self.local(&alias.name, subquery);
                if !alias.columns.is_empty() {
                    binding.projection = Some(
                        alias
                            .columns
                            .iter()
                            .map(|column| self.name(&column.name))
                            .collect(),
                    );
                }
                self.record(&alias.name, binding.object.clone());
                Some(binding)
            }
            _ => None,
        };
        if let Some(binding) = binding {
            scope.subjects.push(binding);
        } else {
            scope.unknown = true;
        }
    }

    fn from(&mut self, from: &[TableWithJoins]) -> Scope {
        let mut scope = Scope::default();
        for source in from {
            self.factor(&source.relation, &mut scope);
            for join in &source.joins {
                use JoinOperator::*;
                let constraint = match &join.join_operator {
                    Join(c) | Inner(c) | Left(c) | Right(c) | FullOuter(c) | LeftOuter(c)
                    | RightOuter(c) | CrossJoin(c) | StraightJoin(c) => Some(c),
                    _ => None,
                };
                if !matches!(
                    constraint,
                    Some(JoinConstraint::On(_) | JoinConstraint::None)
                ) {
                    scope.merged = true;
                }
                self.factor(&join.relation, &mut scope);
            }
        }
        scope
    }

    fn push(&mut self, mut scope: Scope) {
        scope.outer = self.scopes.last().copied();
        self.scopes.push(self.symbols.scopes.len());
        self.symbols.scopes.push(scope);
    }

    fn field(&mut self, qualifier: Option<&Ident>, ident: &Ident) {
        let Some(&scope) = self.scopes.last() else {
            return;
        };
        let name = self.name(ident);
        let range = self.range(ident);
        if range.is_empty() || name.starts_with(['@', '$', ':']) {
            return;
        }
        if let Some(qualifier) = qualifier {
            let alias = self.name(qualifier);
            let object = self
                .scopes
                .iter()
                .rev()
                .filter_map(|id| self.symbols.scopes.get(*id))
                .flat_map(|scope| &scope.subjects)
                .find(|binding| same_name(self.engine, &binding.alias, &alias))
                .map(|binding| binding.object.clone());
            if let Some(object) = object {
                self.record(qualifier, object);
            }
        }
        self.symbols.references.push(Reference {
            scope,
            name,
            qualifier: qualifier.map(|value| self.name(value)),
            qualifier_range: qualifier.map(|value| self.range(value)),
            range,
        });
    }

    fn routine(&mut self, name: &ObjectName) {
        if let Some(name) = single(name) {
            self.record(name, SqlObject::Routine(self.name(name)));
        }
    }
}

impl Visitor for Index<'_> {
    type Break = ();
    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let mut ctes = Vec::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let mut binding = self.local(&cte.alias.name, &cte.query);
                if !cte.alias.columns.is_empty() {
                    binding.projection = Some(
                        cte.alias
                            .columns
                            .iter()
                            .map(|column| self.name(&column.name))
                            .collect(),
                    );
                }
                self.record(&cte.alias.name, binding.object.clone());
                ctes.push(binding);
            }
        }
        self.ctes.push(ctes);
        // ORDER BY is a child of Query in sqlparser, visited after its Select.
        // Set operations must not leak a branch's tables into the outer ORDER BY.
        self.keep_for_order
            .push(matches!(query.body.as_ref(), SetExpr::Select(_)));
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.ctes.pop();
        if self.keep_for_order.pop() == Some(true) {
            self.scopes.pop();
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        let mut scope = self.from(&select.from);
        scope.output_aliases = select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(self.name(alias)),
                _ => None,
            })
            .collect();
        self.push(scope);
        ControlFlow::Continue(())
    }
    fn post_visit_select(&mut self, _: &Select) -> ControlFlow<()> {
        if self.keep_for_order.last() != Some(&true) {
            self.scopes.pop();
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        match statement {
            Statement::Call(function) => self.routine(&function.name),
            Statement::Update(update) => {
                let mut scope = self.from(std::slice::from_ref(&update.table));
                scope.unknown |= update.from.is_some();
                self.push(scope);
                for assignment in &update.assignments {
                    if let AssignmentTarget::ColumnName(target) = &assignment.target
                        && let Some(name) = single(target)
                    {
                        self.field(None, name);
                    }
                }
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                let mut scope = self.from(from);
                scope.unknown |= delete.using.is_some();
                self.push(scope);
            }
            Statement::Insert(insert) => {
                let mut scope = Scope::default();
                if let TableObject::TableName(table) = &insert.table
                    && let Some(name) = single(table)
                {
                    scope.subjects.push(self.named(name, None));
                } else {
                    scope.unknown = true;
                }
                self.push(scope);
                for field in &insert.columns {
                    if let Some(name) = single(field) {
                        self.field(None, name);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
    fn post_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        if matches!(
            statement,
            Statement::Update(_) | Statement::Delete(_) | Statement::Insert(_)
        ) {
            self.scopes.pop();
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(name) => self.field(None, name),
            Expr::CompoundIdentifier(parts) => {
                if let [qualifier, name] = parts.as_slice() {
                    self.field(Some(qualifier), name);
                }
            }
            Expr::Function(function) => self.routine(&function.name),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

pub fn sql_symbols(engine: Engine, sql: &str) -> SqlSymbols {
    let Ok(input) = Input::new(engine, sql) else {
        return SqlSymbols::default();
    };
    let mut index = Index {
        engine,
        input: &input,
        symbols: SqlSymbols::default(),
        scopes: Vec::new(),
        ctes: vec![Vec::new()],
        keep_for_order: Vec::new(),
    };
    let statements = input.parse();
    if let Ok(statements) = &statements {
        for statement in statements {
            if statement.visit(&mut index).is_break() {
                break;
            }
            let changed = match statement {
                Statement::CreateTable(table) => single(&table.name),
                Statement::CreateView(view) => single(&view.name),
                Statement::AlterTable(table) => single(&table.name),
                _ => None,
            };
            if let Some(identifier) = changed {
                let name = index.name(identifier);
                let object = SqlObject::Local {
                    name: name.clone(),
                    definition: index.range(identifier),
                };
                index.record(identifier, object.clone());
                if let Some(scope) = index.ctes.first_mut() {
                    scope.retain(|entry| !same_name(engine, &entry.alias, &name));
                    scope.push(Binding {
                        alias: name,
                        object,
                        projection: None,
                    });
                }
            }
        }
    }
    if statements.as_ref().map_or(true, |statements| {
        statements.iter().any(|statement| {
            matches!(
                statement,
                Statement::CreateFunction(_) | Statement::CreateProcedure { .. }
            )
        })
    }) {
        // Procedural bodies are not necessarily SQL statements. Retain lexical call locations
        // for navigation, without inferring any missing objects or fields from them.
        lexical_calls(engine, sql, &input, 0, &mut index.symbols.occurrences);
        index
            .symbols
            .occurrences
            .sort_by_key(|item| item.range.start);
        index
            .symbols
            .occurrences
            .dedup_by(|a, b| a.range == b.range);
    }
    index.symbols
}

fn lexical_calls(
    engine: Engine,
    sql: &str,
    input: &Input,
    offset: usize,
    out: &mut Vec<SqlOccurrence>,
) {
    let tokens: Vec<_> = input
        .tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
        .collect();
    let mut previous = Keyword::NoKeyword;
    for (index, token) in tokens.iter().enumerate() {
        let start = input.offset(token.span.start);
        let end = input.offset(token.span.end);
        if let Token::DollarQuotedString(body) = &token.token
            && offset == 0
            && let Some(inner) = sql
                .get(start..end)
                .and_then(|quoted| quoted.find(&body.value))
            && let Ok(nested) = Input::new(engine, &body.value)
        {
            lexical_calls(engine, &body.value, &nested, start + inner, out);
        }
        if let Token::Word(word) = &token.token {
            if tokens
                .get(index + 1)
                .is_some_and(|item| item.token == Token::Period)
            {
                previous = Keyword::NoKeyword;
                continue;
            }
            let mut name = word.value.clone();
            if engine == Engine::Postgres && word.quote_style.is_none() {
                name.make_ascii_lowercase();
            }
            let object = if matches!(
                previous,
                Keyword::CALL | Keyword::FUNCTION | Keyword::PROCEDURE
            ) || tokens
                .get(index + 1)
                .is_some_and(|token| token.token == Token::LParen)
                && word.keyword == Keyword::NoKeyword
            {
                Some(SqlObject::Routine(name))
            } else if matches!(
                previous,
                Keyword::FROM | Keyword::JOIN | Keyword::UPDATE | Keyword::INTO
            ) {
                Some(SqlObject::Table(name))
            } else {
                None
            };
            if let Some(object) = object {
                out.push(SqlOccurrence {
                    range: offset + start..offset + end,
                    object,
                });
            }
            previous = word.keyword;
        } else {
            previous = Keyword::NoKeyword;
        }
    }
}

type Columns = BTreeMap<String, Vec<(String, String)>>;

fn closest<'a>(name: &str, choices: impl Iterator<Item = &'a str>) -> Option<String> {
    if name.len() > 80 {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    choices
        .take(1024)
        .filter_map(|candidate| {
            if candidate.len().abs_diff(name.len()) > 2 || candidate.len() > 80 {
                return None;
            }
            let distance = lower
                .bytes()
                .zip(candidate.bytes())
                .filter(|(a, b)| !a.eq_ignore_ascii_case(b))
                .count()
                + candidate.len().abs_diff(name.len());
            let matching = lower
                .bytes()
                .zip(candidate.bytes())
                .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                .count();
            (distance <= 2 || matching >= 3).then_some((distance, candidate))
        })
        .min()
        .map(|(_, choice)| choice.to_owned())
}

pub fn check_sql_symbols(
    engine: Engine,
    symbols: &mut SqlSymbols,
    tables: &[String],
    complete: bool,
    columns: &Columns,
) -> Vec<SqlProblem> {
    let mut problems = Vec::new();
    let table_name = |name: &str| tables.iter().find(|table| same_name(engine, table, name));
    for (name, range) in &symbols.declarations {
        if complete
            && table_name(name).is_none()
            && !name.starts_with("pg_")
            && !name.to_ascii_lowercase().starts_with("sqlite_")
            && !name.eq_ignore_ascii_case("dual")
        {
            problems.push(SqlProblem {
                message: "Unknown table or view",
                range: range.clone(),
                name: name.clone(),
                suggestion: closest(name, tables.iter().map(String::as_str)),
            });
        }
    }
    for reference in &symbols.references {
        if problems.len() >= 64 {
            break;
        }
        let mut scope_id = Some(reference.scope);
        let mut candidates = Vec::new();
        let mut visible = Vec::new();
        let mut certain = true;
        let mut qualifier_seen = false;
        let mut aliases = Vec::new();
        let mut aliases_known = complete;
        while let Some(scope) = scope_id.and_then(|id| symbols.scopes.get(id)) {
            scope_id = scope.outer;
            if scope.unknown
                || (reference.qualifier.is_none()
                    && scope
                        .output_aliases
                        .iter()
                        .any(|alias| same_name(engine, alias, &reference.name)))
            {
                certain = false;
                break;
            }
            for subject in &scope.subjects {
                if let Some(qualifier) = &reference.qualifier
                    && !same_name(engine, qualifier, &subject.alias)
                {
                    aliases.push(subject.alias.as_str());
                    aliases_known &= match &subject.object {
                        SqlObject::Table(name) => table_name(name)
                            .and_then(|table| columns.get(table))
                            .is_some_and(|fields| {
                                !fields.is_empty()
                                    && !fields
                                        .iter()
                                        .any(|(field, _)| same_name(engine, field, qualifier))
                            }),
                        SqlObject::Local { .. } => {
                            subject.projection.as_ref().is_some_and(|fields| {
                                !fields
                                    .iter()
                                    .any(|field| same_name(engine, field, qualifier))
                            })
                        }
                        _ => false,
                    };
                    continue;
                }
                qualifier_seen = true;
                match &subject.object {
                    SqlObject::Table(name) => {
                        let Some(table) = table_name(name) else {
                            certain = false;
                            continue;
                        };
                        let Some(fields) = columns.get(table).filter(|fields| !fields.is_empty())
                        else {
                            certain = false;
                            continue;
                        };
                        for (field, _) in fields {
                            visible.push(field.as_str());
                            if same_name(engine, field, &reference.name) {
                                candidates.push((
                                    subject.alias.clone(),
                                    SqlObject::Column {
                                        table: table.clone(),
                                        name: field.clone(),
                                    },
                                ));
                            }
                        }
                    }
                    SqlObject::Local { .. } => {
                        let Some(fields) = &subject.projection else {
                            certain = false;
                            continue;
                        };
                        for field in fields {
                            visible.push(field.as_str());
                            if same_name(engine, field, &reference.name) {
                                candidates.push((subject.alias.clone(), subject.object.clone()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !candidates.is_empty() || reference.qualifier.is_some() && qualifier_seen {
                if candidates.len() > 1 && scope.merged {
                    certain = false;
                }
                break;
            }
        }
        if !certain {
            continue;
        }
        if !qualifier_seen
            && aliases_known
            && !aliases.is_empty()
            && let (Some(qualifier), Some(range)) =
                (&reference.qualifier, &reference.qualifier_range)
        {
            problems.push(SqlProblem {
                range: range.clone(),
                message: "Unknown table alias",
                name: qualifier.clone(),
                suggestion: closest(qualifier, aliases.into_iter()),
            });
            continue;
        }
        let range = reference.range.clone();
        match candidates.as_slice() {
            [(_, object)] => symbols.occurrences.push(SqlOccurrence {
                range,
                object: object.clone(),
            }),
            [] if qualifier_seen
                && !visible.is_empty()
                && !matches!(
                    reference.name.to_ascii_lowercase().as_str(),
                    "rowid"
                        | "oid"
                        | "_rowid_"
                        | "ctid"
                        | "xmin"
                        | "xmax"
                        | "tableoid"
                        | "current_user"
                        | "current_date"
                        | "current_time"
                        | "current_timestamp"
                ) =>
            {
                problems.push(SqlProblem {
                    range,
                    message: "Unknown column",
                    name: reference.name.clone(),
                    suggestion: closest(&reference.name, visible.into_iter()),
                });
            }
            [] => {}
            [(first, _), ..] => problems.push(SqlProblem {
                range,
                message: "Ambiguous column",
                name: reference.name.clone(),
                suggestion: Some(format!("{first}.{}", reference.name)),
            }),
        }
    }
    problems.sort_by_key(|problem| problem.range.start);
    problems.truncate(64);
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(sql: &str) -> (SqlSymbols, Vec<SqlProblem>) {
        let mut symbols = sql_symbols(Engine::Sqlite, sql);
        let columns = Columns::from([
            (
                "books".into(),
                vec![
                    ("id".into(), "INTEGER".into()),
                    ("title".into(), "TEXT".into()),
                ],
            ),
            (
                "orders".into(),
                vec![
                    ("id".into(), "INTEGER".into()),
                    ("quantity".into(), "INTEGER".into()),
                ],
            ),
        ]);
        let names = columns.keys().cloned().collect::<Vec<_>>();
        let problems = check_sql_symbols(Engine::Sqlite, &mut symbols, &names, true, &columns);
        (symbols, problems)
    }

    #[test]
    fn records_precise_scope_and_unicode_ranges() {
        let sql = "SELECT '书', b.titel, id, o.quantity FROM books b JOIN orders o ON o.id=b.id";
        let (symbols, problems) = inspect(sql);
        let labels = problems
            .iter()
            .map(|problem| {
                (
                    problem.message,
                    sql.get(problem.range.clone()),
                    problem.suggestion.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            [
                ("Unknown column", Some("titel"), Some("title")),
                ("Ambiguous column", Some("id"), Some("b.id"))
            ]
        );
        assert!(
            symbols
                .occurrences
                .iter()
                .any(|occurrence| occurrence.object
                    == SqlObject::Column {
                        table: "orders".into(),
                        name: "quantity".into()
                    })
        );
    }

    #[test]
    fn recognizes_mutation_targets_and_avoids_secondary_errors() {
        for sql in [
            "SELECT missing FROM boooks",
            "DELETE FROM boooks WHERE id=1",
            "INSERT INTO boooks (id) VALUES (1)",
        ] {
            let (_, problems) = inspect(sql);
            assert_eq!(problems.len(), 1, "{sql}");
            assert_eq!(
                problems.first().map(|p| p.message),
                Some("Unknown table or view")
            );
        }
        for sql in [
            "UPDATE books SET bad='x' WHERE id=1",
            "INSERT INTO books (bad) VALUES (1)",
            "DELETE FROM books WHERE bad=1",
        ] {
            let (_, problems) = inspect(sql);
            assert_eq!(
                problems.first().map(|p| p.message),
                Some("Unknown column"),
                "{sql}"
            );
        }
    }

    #[test]
    fn avoids_guesses_for_partial_catalogs_aliases_and_joins() {
        for sql in [
            "WITH books AS (SELECT 1 AS computed) SELECT b.computed FROM books b",
            "SELECT b.title, (SELECT quantity FROM orders WHERE orders.id=b.id) FROM books b",
            "SELECT title AS quantity FROM books ORDER BY quantity",
            "SELECT id FROM books JOIN orders USING (id)",
            "SELECT id FROM books NATURAL JOIN orders",
            "SELECT x.title FROM (SELECT * FROM books) x",
            "SELECT x.id FROM external.other AS x",
            "SELECT id FROM books UNION SELECT quantity FROM orders",
        ] {
            let (_, problems) = inspect(sql);
            assert!(problems.is_empty(), "{sql}: {problems:?}");
        }
        let mut unknown = sql_symbols(Engine::Postgres, "SELECT name FROM missing");
        assert!(
            check_sql_symbols(Engine::Postgres, &mut unknown, &[], false, &Columns::new())
                .is_empty()
        );
        assert!(
            check_sql_symbols(
                Engine::Postgres,
                &mut unknown,
                &["missing".into()],
                true,
                &Columns::new()
            )
            .is_empty()
        );
    }

    #[test]
    fn records_routine_calls_without_strings_or_comments() {
        for text in [
            "CALL rebuild_cache(1); -- CALL ignore(2)",
            "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN CALL rebuild_cache(1); RAISE NOTICE 'CALL ignore(2)'; END $$",
        ] {
            let symbols = sql_symbols(Engine::Postgres, text);
            assert!(
                symbols.occurrences.iter().any(|entry| entry.object
                    == SqlObject::Routine("rebuild_cache".into())
                    && text.get(entry.range.clone()) == Some("rebuild_cache")),
                "{symbols:?}"
            );
            assert!(
                !symbols
                    .occurrences
                    .iter()
                    .any(|entry| entry.object == SqlObject::Routine("ignore".into()))
            );
        }
    }
    #[test]
    fn respects_order_by_names_and_not_yet_applied_scripts() {
        let (_, issues) = inspect("SELECT title FROM books ORDER BY titel");
        assert_eq!(
            issues.first().map(|issue| issue.message),
            Some("Unknown column")
        );
        assert!(
            inspect("CREATE TABLE later (id INTEGER PRIMARY KEY); SELECT id FROM later")
                .1
                .is_empty()
        );
        assert!(
            inspect("SELECT title AS current_title FROM books ORDER BY current_title")
                .1
                .is_empty()
        );
    }

    #[test]
    fn finds_calls_in_accepted_postgres_function_bodies() {
        let sql = "CREATE OR REPLACE FUNCTION public.daily() RETURNS void AS $$ BEGIN CALL rebuild_cache(1); END $$ LANGUAGE plpgsql;";
        let entries = sql_symbols(Engine::Postgres, sql).occurrences;
        assert!(
            entries.iter().any(
                |entry| entry.object == SqlObject::Routine("rebuild_cache".into())
                    && sql.get(entry.range.clone()) == Some("rebuild_cache")
            ),
            "{entries:?}"
        );
    }
    #[test]
    fn reports_an_unknown_qualifier_only_in_a_resolved_scope() {
        let (_, issues) = inspect("SELECT bad.id FROM books AS b");
        assert_eq!(
            issues.first().map(|issue| issue.message),
            Some("Unknown table alias")
        );
        assert!(
            inspect("SELECT other.id FROM external.books AS b")
                .1
                .is_empty()
        );
        let mut symbols = sql_symbols(
            Engine::Sqlite,
            "SELECT id FROM books JOIN orders ON orders.id=books.id",
        );
        let columns = Columns::from([
            ("books".into(), vec![("id".into(), "INTEGER".into())]),
            ("orders".into(), Vec::new()),
        ]);
        let issues = check_sql_symbols(
            Engine::Sqlite,
            &mut symbols,
            &["books".into(), "orders".into()],
            true,
            &columns,
        );
        assert!(issues.is_empty());
        assert!(
            !symbols
                .occurrences
                .iter()
                .any(|entry| matches!(&entry.object, SqlObject::Column { .. })
                    && entry.range.start == 7)
        );
    }
}
