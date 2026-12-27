use super::*;
use database_core::{
    SqlCompletionContext, SqlCompletionPosition, SqlRelation, sql_completion_context,
};
use editor::{CompletionContext, CompletionProvider};
use language::{Anchor, CodeLabelBuilder, HighlightId, ToOffset as _};
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use uuid::Uuid;

pub(super) type Columns = BTreeMap<String, Vec<(String, String)>>;

pub(crate) fn column_definitions(page: Page) -> Vec<(String, String)> {
    // Metadata rows can arrive in a different order on each driver. Match the
    // exact identifier and keep comments out of inserted SQL.
    let mut fields = Vec::new();
    let mut comments = BTreeMap::new();
    for row in page.rows {
        let mut cells = row.into_iter();
        let (Some(Some(kind)), Some(Some(name))) = (cells.next(), cells.next()) else {
            continue;
        };
        let text = cells.next().flatten().unwrap_or_default();
        let label: String = text
            .chars()
            .filter(|ch| {
                !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
            .take(128)
            .collect();
        match kind.as_str() {
            "column" => fields.push((name, label)),
            "column comment" if !label.is_empty() => {
                comments.insert(name, label);
            }
            _ => {}
        }
    }
    for (name, definition) in &mut fields {
        if let Some(comment) = comments.remove(name) {
            definition.push_str(" · ");
            definition.push_str(&comment);
        }
    }
    fields
}

#[derive(Clone)]
pub(super) struct SqlProvider {
    panel: Entity<DatabasePanel>,
    source: Source,
    session_id: Option<Uuid>,
    object: Option<String>,
    owner: std::rc::Weak<()>,
}

pub(super) struct Catalog {
    pub tables: Vec<String>,
    pub views: BTreeSet<String>,
    pub complete: bool,
}

impl SqlProvider {
    pub(super) fn new(console: &Console) -> Self {
        Self {
            panel: console.panel.clone(),
            source: console.source.clone(),
            session_id: console.binding.as_deref().copied(),
            object: console.object.clone(),
            owner: console
                .sql
                .as_ref()
                .map(|sql| Rc::downgrade(&sql.completion_owner))
                .unwrap_or_default(),
        }
    }

    pub(super) async fn catalog(
        &self,
        revision: Option<(Uuid, Uuid)>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> anyhow::Result<Catalog> {
        let task = cx.update(|window, cx| {
            if revision.is_none() || self.revision(cx) != revision {
                return Task::ready(Ok(Arc::new(Page {
                    truncated: true,
                    ..Page::default()
                })));
            }
            DatabasePanel::catalog(self.panel.clone(), self.source.clone(), window, cx)
        })?;
        let page = task.await?;
        cx.background_spawn(async move {
            let mut views = BTreeSet::new();
            let mut tables = Vec::with_capacity(page.rows.len());
            for row in &page.rows {
                let Some(name) = row.first().and_then(Option::as_ref) else {
                    continue;
                };
                if row
                    .get(1)
                    .and_then(Option::as_ref)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("view"))
                {
                    views.insert(name.clone());
                }
                tables.push(name.clone());
            }
            Ok(Catalog {
                tables,
                views,
                complete: !page.truncated && page.next.is_none(),
            })
        })
        .await
    }

    pub(super) async fn columns(
        &self,
        revision: Option<(Uuid, Uuid)>,
        tables: &[String],
        names: BTreeSet<String>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> anyhow::Result<Columns> {
        let mut columns = Columns::new();
        let mut budget = database_core::MAX_BYTES;
        let mut names = names
            .into_iter()
            .filter_map(|name| known_table(tables, &name).map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter();
        while names.len() > 0 {
            let batch = cx.update(|window, cx| {
                if revision.is_none() || self.revision(cx) != revision {
                    return Vec::new();
                }
                names
                    .by_ref()
                    .take(2)
                    .map(|table| {
                        let task = DatabasePanel::columns(
                            self.panel.clone(),
                            self.source.clone(),
                            table.clone(),
                            window,
                            cx,
                        );
                        (table, task)
                    })
                    .collect::<Vec<_>>()
            })?;
            if batch.is_empty() {
                break;
            }
            for (table, task) in batch {
                if let Some(fields) = task.await.log_err() {
                    let bytes = fields
                        .iter()
                        .map(|(name, definition)| {
                            name.len() + definition.len() + size_of::<(String, String)>()
                        })
                        .sum::<usize>();
                    if bytes > budget {
                        return Ok(columns);
                    }
                    budget -= bytes;
                    columns.insert(table, fields);
                }
            }
        }
        Ok(columns)
    }
    pub(super) fn revision(&self, cx: &App) -> Option<(Uuid, Uuid)> {
        let connection = self.panel.read(cx).connection_for(&self.source)?;
        if self.owner.strong_count() == 0
            || self.session_id != Some(connection.session.id)
            || self.source.lists_databases()
        {
            return None;
        }
        (connection.session.active() && connection.session.source() == &self.source)
            .then_some((connection.session.id, connection.revision))
    }
}

impl CompletionProvider for SqlProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        _: CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        let current = buffer.read(cx);
        if current.len() > MAX_CELL {
            return Task::ready(Ok(Vec::new()));
        }
        let offset = position.to_offset(current);
        let sql = current.text();
        let buffer = buffer.clone();
        let revision = self.revision(cx);
        let provider = self.clone();
        let engine = self.source.engine;

        let parse = cx.background_spawn(async move {
            let context = sql_completion_context(engine, &sql, offset);
            (sql, context)
        });
        cx.spawn_in(window, async move |editor, cx| {
            let (sql, Some(mut context)) = parse.await else {
                return Ok(Vec::new());
            };
            let Some(previous) = sql.get(context.replace.clone()) else {
                return Ok(Vec::new());
            };
            let Catalog { tables, views, .. } =
                if context.position == SqlCompletionPosition::Statement {
                    Catalog {
                        tables: Vec::new(),
                        views: Default::default(),
                        complete: false,
                    }
                } else {
                    match provider.catalog(revision, cx).await {
                        Ok(catalog) => catalog,
                        Err(error) => {
                            anyhow::Result::<()>::Err(error).log_err();
                            cx.update(|_, cx| Catalog {
                                tables: provider.panel.read(cx).object_names(&provider.source),
                                views: provider.panel.read(cx).view_names(&provider.source),
                                complete: false,
                            })?
                        }
                    }
                };
            if context.position == SqlCompletionPosition::Column
                && context.relations.is_empty()
                && context.qualifier.is_none()
                && let Some(table) = &provider.object
                && tables.contains(table)
            {
                context.relations.push(SqlRelation {
                    table: table.clone(),
                    alias: None,
                    columns: Vec::new(),
                    derived: false,
                });
            }
            let names = if context.position == SqlCompletionPosition::Column {
                context
                    .relations
                    .iter()
                    .filter(|relation| !relation.derived)
                    .map(|relation| relation.table.clone())
                    .collect()
            } else {
                BTreeSet::new()
            };
            let columns = provider.columns(revision, &tables, names, cx).await?;
            let range = context.replace.clone();
            let previous = previous.to_owned();
            let candidates = cx
                .background_spawn(async move {
                    candidates(&context, engine, &previous, &tables, &views, &columns)
                })
                .await;
            editor.update(cx, |editor, cx| {
                if provider.owner.strong_count() == 0
                    || provider.revision(cx) != revision
                    || buffer.read(cx).len() != sql.len()
                    || buffer.read(cx).text() != sql
                    || editor
                        .selections
                        .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                        .head()
                        .0
                        != offset
                {
                    return Vec::new();
                }
                let buffer = buffer.read(cx);
                let range = buffer.anchor_before(range.start)..buffer.anchor_after(range.end);
                let completions = candidates
                    .into_iter()
                    .map(|choice| choice.completion(range.clone(), cx))
                    .collect();
                vec![CompletionResponse {
                    completions,
                    display_options: CompletionDisplayOptions {
                        dynamic_width: true,
                    },
                    is_incomplete: true,
                }]
            })
        })
    }

    fn is_completion_trigger(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        text: &str,
        _: bool,
        _: &mut Context<Editor>,
    ) -> bool {
        let mut characters = text.chars();
        characters.next().is_some_and(|character| {
            character.is_alphanumeric()
                || matches!(character, '_' | '.' | ' ' | ',' | '(' | '"' | '`' | '[')
        }) && characters.next().is_none()
    }

    fn sort_completions(&self) -> bool {
        false
    }
    fn filter_completions(&self) -> bool {
        false
    }
}

fn known_table<'a>(tables: &'a [String], name: &str) -> Option<&'a str> {
    if let Some(table) = tables.iter().find(|table| table.as_str() == name) {
        return Some(table);
    }
    let mut matches = tables
        .iter()
        .filter(|table| table.eq_ignore_ascii_case(name));
    let table = matches.next()?;
    matches.next().is_none().then_some(table.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Field,
    Relation,
    Table,
    View,
    Keyword,
    Function,
}

struct Choice {
    kind: Kind,
    name: String,
    insert: String,
    detail: String,
}

impl Choice {
    fn completion(self, replace_range: Range<Anchor>, cx: &App) -> Completion {
        let (icon, capture, color) = match self.kind {
            Kind::Field => (IconName::Hash, "property", Color::Accent),
            Kind::Relation => (IconName::AtSign, "variable", Color::Muted),
            Kind::Table => (IconName::Table, "type", Color::Accent),
            Kind::View => (IconName::Eye, "type", Color::Accent),
            Kind::Keyword => (IconName::Code, "keyword", Color::Muted),
            Kind::Function => (IconName::BoltOutlined, "function", Color::Success),
        };
        let highlight = |name| cx.theme().syntax().highlight_id(name).map(HighlightId::new);
        let mut label = CodeLabelBuilder::default();
        label.push_str(&self.name, highlight(capture));
        if self.kind == Kind::Function {
            label.push_str("(…)", None);
        }
        if !self.detail.is_empty() {
            label.push_str("  ", None);
            label.push_str(&self.detail, None);
        }
        label.respan_filter_range(Some(&self.name));
        Completion {
            match_start: Some(replace_range.start),
            replace_range,
            new_text: self.insert,
            label: label.build(),
            source: CompletionSource::Custom,
            icon_path: Some(icon.path().into()),
            icon_color: Some(color.color(cx)),
            documentation: None,
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: None,
            group: None,
        }
    }
}

fn quoted(engine: Engine, name: &str, previous: &str) -> String {
    let quote = match previous.chars().next() {
        Some(character @ ('"' | '`' | '[')) => character,
        _ => {
            if name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
                && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                && !(engine == Engine::Postgres && name.chars().any(char::is_uppercase))
                && !matches!(
                    name.to_ascii_uppercase().as_str(),
                    "SELECT"
                        | "FROM"
                        | "WHERE"
                        | "ORDER"
                        | "GROUP"
                        | "LIMIT"
                        | "TABLE"
                        | "USER"
                        | "KEY"
                        | "INDEX"
                        | "JOIN"
                        | "AS"
                        | "BY"
                        | "UPDATE"
                        | "DELETE"
                        | "INSERT"
                        | "VALUES"
                        | "SET"
                        | "PRIMARY"
                        | "NULL"
                )
            {
                return name.to_owned();
            }
            if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                '`'
            } else {
                '"'
            }
        }
    };
    let end = if quote == '[' { ']' } else { quote };
    let escaped = name.replace(end, &format!("{end}{end}"));
    format!("{quote}{escaped}{end}")
}

fn candidates(
    context: &SqlCompletionContext,
    engine: Engine,
    previous: &str,
    tables: &[String],
    views: &BTreeSet<String>,
    columns: &Columns,
) -> Vec<Choice> {
    let prefix = context.prefix.to_lowercase();
    let mut seen = BTreeSet::new();
    let mut choices = Vec::new();
    let mut push = |kind: Kind, name: &str, insert: String, detail: String| {
        if name.is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
            return;
        }
        let lower = name.to_lowercase();
        let rank = if prefix.is_empty() || lower == prefix {
            0
        } else if lower.starts_with(&prefix) {
            1
        } else if lower.contains(&prefix) {
            2
        } else {
            return;
        };
        if !seen.insert((kind, insert.clone())) {
            return;
        }
        let detail = detail
            .chars()
            .filter(|ch| !ch.is_control())
            .take(72)
            .collect();
        choices.push((
            rank,
            Choice {
                kind,
                name: name.to_owned(),
                insert,
                detail,
            },
        ));
    };
    if context.position == SqlCompletionPosition::Table {
        for relation in &context.relations {
            push(
                Kind::Table,
                &relation.table,
                quoted(engine, &relation.table, previous),
                "CTE".to_owned(),
            );
        }
        for table in tables {
            if context
                .relations
                .iter()
                .any(|relation| &relation.table == table)
            {
                continue;
            }
            let (kind, detail) = if views.contains(table) {
                (Kind::View, ui::t("View"))
            } else {
                (Kind::Table, ui::t("Table"))
            };
            push(
                kind,
                table,
                quoted(engine, table, previous),
                detail.to_owned(),
            );
        }
    }
    if context.position == SqlCompletionPosition::Column {
        for relation in &context.relations {
            let table = &relation.table;
            let qualifier = relation.alias.as_deref().unwrap_or(table);
            if context.qualifier.is_none() {
                push(
                    Kind::Relation,
                    qualifier,
                    quoted(engine, qualifier, previous),
                    if relation.alias.is_some() {
                        table.clone()
                    } else if relation.derived {
                        "CTE".to_owned()
                    } else if views.contains(table) {
                        ui::t("View").to_owned()
                    } else {
                        ui::t("Table").to_owned()
                    },
                );
            }
            let mut field = |name: &str, definition: &str| {
                let mut insert = quoted(engine, name, previous);
                if context.qualifier.is_none() && context.relations.len() > 1 {
                    insert = format!("{}.{}", quoted(engine, qualifier, ""), insert);
                }
                let origin = if qualifier != table {
                    format!("{table} {qualifier}")
                } else {
                    table.clone()
                };
                let detail = if definition.is_empty() {
                    origin
                } else {
                    format!("{definition}  ·  {origin}")
                };
                push(Kind::Field, name, insert, detail);
            };
            if relation.derived {
                for name in &relation.columns {
                    field(name, "");
                }
            } else if let Some(known) = known_table(tables, table)
                && let Some(fields) = columns.get(known)
            {
                for (name, definition) in fields {
                    field(name, definition);
                }
            }
        }
    }
    if !previous.starts_with(['"', '`', '[']) {
        for &name in &context.keywords {
            push(
                Kind::Keyword,
                name,
                name.to_owned(),
                ui::t("Keyword").to_owned(),
            );
        }
        for &name in &context.functions {
            push(
                Kind::Function,
                name,
                name.to_owned(),
                ui::t("Function").to_owned(),
            );
        }
    }
    choices.sort_by_key(|(rank, choice)| (*rank, choice.kind));
    choices
        .into_iter()
        .take(128)
        .map(|(_, choice)| choice)
        .collect()
}

impl Console {
    pub(super) fn install_completions(&mut self, cx: &mut Context<Self>) {
        if !self.source.engine.is_sql() {
            return;
        }
        if let Some(sql) = &mut self.sql {
            // A different console may keep the previous session alive after a target switch.
            sql.completion_owner = Rc::new(());
        }
        let provider = Rc::new(SqlProvider::new(self));
        self.editor.update(cx, |editor, _| {
            editor.set_completion_provider(Some(provider));
            editor.set_show_completions_on_input(Some(true));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_are_only_labels_and_keep_case_sensitive_column_identity() {
        let mut page = Page::new(&["kind", "name", "definition"]);
        for (kind, name, text) in [
            ("column comment", "A", "总计\n\u{202e}units"),
            ("column", "a", "TEXT"),
            ("index", "a", "index definition"),
            ("column", "A", "INTEGER"),
        ] {
            page.push(vec![
                Some(kind.into()),
                Some(name.into()),
                Some(text.into()),
            ]);
        }
        let fields = column_definitions(page);
        assert_eq!(
            fields,
            vec![
                ("a".into(), "TEXT".into()),
                ("A".into(), "INTEGER · 总计units".into())
            ]
        );
    }

    fn complete(sql: &str, offset: usize) -> anyhow::Result<Vec<Choice>> {
        let engine = Engine::Sqlite;
        let context = sql_completion_context(engine, sql, offset)
            .ok_or_else(|| anyhow::anyhow!("missing context"))?;
        let columns = Columns::from([
            (
                "orders".into(),
                vec![
                    ("order_id".into(), "INTEGER".into()),
                    ("amount".into(), "DECIMAL(18,2)".into()),
                ],
            ),
            (
                "people".into(),
                vec![("person_id".into(), "INTEGER".into())],
            ),
        ]);
        Ok(candidates(
            &context,
            engine,
            sql.get(context.replace.clone()).unwrap_or_default(),
            &columns.keys().cloned().collect::<Vec<_>>(),
            &BTreeSet::new(),
            &columns,
        ))
    }

    #[test]
    fn labels_views_separately_from_tables() -> anyhow::Result<()> {
        let sql = "SELECT * FROM ";
        let context = sql_completion_context(Engine::Sqlite, sql, sql.len())
            .ok_or_else(|| anyhow::anyhow!("missing FROM context"))?;
        let choices = candidates(
            &context,
            Engine::Sqlite,
            "",
            &["available".into(), "books".into()],
            &BTreeSet::from(["available".to_owned()]),
            &Columns::new(),
        );
        assert!(choices.iter().any(|item| item.name == "available"
            && item.kind == Kind::View
            && item.detail == ui::t("View")));
        assert!(
            choices
                .iter()
                .any(|item| item.name == "books" && item.detail == ui::t("Table"))
        );
        Ok(())
    }

    #[test]
    fn aliases_lookup_the_matching_table_and_add_provenance() -> anyhow::Result<()> {
        let choices = complete(
            "SELECT o. FROM orders o JOIN people p ON o.order_id=p.person_id",
            "SELECT o.".len(),
        )?;
        assert!(choices.iter().any(|item| item.insert == "amount"
            && item.detail.contains("DECIMAL(18,2)")
            && item.detail.contains("orders")));
        assert!(!choices.iter().any(|item| item.insert == "person_id"));
        Ok(())
    }

    #[test]
    fn offers_tables_keywords_functions_and_preserves_quotes() -> anyhow::Result<()> {
        for (input, expected) in [
            ("sel", "SELECT"),
            ("SELECT co", "COUNT"),
            ("SELECT * FROM or", "orders"),
        ] {
            let choices = complete(input, input.len())?;
            assert!(
                choices.iter().any(|item| item.insert == expected),
                "{input}"
            );
        }
        assert_eq!(quoted(Engine::Postgres, "Mixed", ""), "\"Mixed\"");
        assert_eq!(quoted(Engine::Mysql, "a`b", "`a"), "`a``b`");
        Ok(())
    }

    #[test]
    fn derived_columns_do_not_fall_through_to_a_real_table() -> anyhow::Result<()> {
        let sql = "WITH orders AS (SELECT 1 AS literal) SELECT o. FROM orders o";
        let offset = sql
            .find("o.")
            .ok_or_else(|| anyhow::anyhow!("missing alias"))?
            + 2;
        let choices = complete(sql, offset)?;
        assert!(choices.iter().any(|item| item.insert == "literal"));
        assert!(!choices.iter().any(|item| item.insert == "amount"));
        Ok(())
    }
}
