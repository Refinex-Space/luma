use crate::{Engine, Page, Session, Source};

/// Missing objects are absent from the selected, complete metadata snapshot only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MappingStatus {
    Matched,
    MissingTable,
    MissingColumn,
    Ambiguous,
    Unknown,
    Disconnected,
}

pub struct MappingTarget<'a> {
    pub catalog: Option<&'a str>,
    pub schema: Option<&'a str>,
    pub table: &'a str,
    pub column: Option<&'a str>,
}

impl MappingTarget<'_> {
    /// For local UI use only. Supply the active session's unfiltered catalog and
    /// already available column metadata, never a loader or an Agent result.
    pub fn check<'a>(
        &self,
        session: &Session,
        objects: &Page,
        cached_columns: impl FnOnce(&str) -> Option<&'a [(String, String)]>,
    ) -> MappingStatus {
        if !session.active() {
            return MappingStatus::Disconnected;
        }
        let source = session.source();
        if source.production
            || !self.in_scope(source)
            || objects.truncated
            || objects.next.is_some()
            || objects.columns != ["name", "type"]
        {
            return MappingStatus::Unknown;
        }
        let status = self.compare(source.engine, objects, cached_columns);
        if session.active() {
            status
        } else {
            MappingStatus::Disconnected
        }
    }

    fn in_scope(&self, source: &Source) -> bool {
        let matches_database = |qualifier: &str| {
            identifier(source.engine, qualifier).is_some_and(|name| name == source.database)
        };
        match source.engine {
            Engine::Sqlite => {
                self.catalog.is_none()
                    && self.schema.is_none_or(|schema| {
                        identifier(source.engine, schema)
                            .is_some_and(|name| name.eq_ignore_ascii_case("main"))
                    })
            }
            // The catalog is scoped to current_schema() but does not include its name.
            Engine::Postgres => self.schema.is_none() && self.catalog.is_none_or(matches_database),
            Engine::Mysql | Engine::Mariadb => {
                !source.lists_databases()
                    && self.catalog.is_none_or(matches_database)
                    && self.schema.is_none_or(matches_database)
            }
            Engine::Redis | Engine::Elasticsearch => false,
        }
    }

    fn compare<'a>(
        &self,
        engine: Engine,
        objects: &Page,
        cached_columns: impl FnOnce(&str) -> Option<&'a [(String, String)]>,
    ) -> MappingStatus {
        use MappingStatus::*;
        let Some(table) = identifier(engine, self.table) else {
            return Unknown;
        };
        let mut found = None;
        for row in &objects.rows {
            let [Some(name), Some(kind)] = row.as_slice() else {
                return Unknown;
            };
            if name.is_empty() || kind.is_empty() {
                return Unknown;
            }
            if same_identifier(engine, &table, name) && found.replace((name, kind)).is_some() {
                return Ambiguous;
            }
        }
        let Some((name, kind)) = found else {
            return MissingTable;
        };
        if !kind.eq_ignore_ascii_case("table") && !kind.eq_ignore_ascii_case("base table") {
            return Unknown;
        }
        // MySQL's lower_case_table_names is not part of the cached metadata.
        if matches!(engine, Engine::Mysql | Engine::Mariadb) && name != &table {
            return Unknown;
        }
        let Some(column) = self.column else {
            return Matched;
        };
        let Some(column) = identifier(engine, column) else {
            return Unknown;
        };
        let Some(columns) = cached_columns(name) else {
            return Unknown;
        };
        if columns.is_empty() || columns.iter().any(|(name, _)| name.is_empty()) {
            return Unknown;
        }
        match columns
            .iter()
            .filter(|(name, _)| same_identifier(engine, &column, name))
            .count()
        {
            0 => MissingColumn,
            1 => Matched,
            _ => Ambiguous,
        }
    }
}

fn same_identifier(engine: Engine, target: &str, actual: &str) -> bool {
    if engine == Engine::Postgres {
        target == actual
    } else {
        target.eq_ignore_ascii_case(actual)
    }
}

fn identifier(engine: Engine, text: &str) -> Option<String> {
    if text.is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
        return None;
    }
    let (open, close, escaped) = match text.chars().next()? {
        '"' => ("\"", "\"", "\"\""),
        '`' => ("`", "`", "``"),
        '[' if engine == Engine::Sqlite => ("[", "]", "]]"),
        _ => {
            if !text.starts_with(|character: char| character == '_' || character.is_alphabetic())
                || !text
                    .chars()
                    .all(|character| character == '_' || character.is_alphanumeric())
            {
                return None;
            }
            return Some(if engine == Engine::Postgres {
                text.to_ascii_lowercase()
            } else {
                text.to_owned()
            });
        }
    };
    let inner = text.strip_prefix(open)?.strip_suffix(close)?;
    if inner.is_empty() || inner.replace(escaped, "").contains(close) {
        return None;
    }
    Some(inner.replace(escaped, close))
}

#[cfg(test)]
mod tests {
    use super::{MappingStatus::*, *};
    use crate::Grant;
    use uuid::Uuid;

    fn source(engine: Engine) -> Source {
        Source {
            route: Default::default(),
            id: Uuid::new_v4(),
            name: String::new(),
            engine,
            database: "catalog".into(),
            host: "test.invalid".into(),
            port: engine.port(),
            user: "test".into(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        }
    }

    fn catalog(tables: &[&str]) -> Page {
        let mut objects = Page::new(&["name", "type"]);
        for table in tables {
            assert!(objects.push(vec![Some((*table).into()), Some("BASE TABLE".into())]));
        }
        objects
    }

    fn books() -> MappingTarget<'static> {
        MappingTarget {
            catalog: None,
            schema: None,
            table: "books",
            column: None,
        }
    }

    #[test]
    fn missing_requires_complete_catalog_and_columns() {
        let session = Session::new(source(Engine::Sqlite), Grant::None);
        let mut objects = catalog(&[]);
        let mut target = books();
        assert_eq!(target.check(&session, &objects, |_| None), MissingTable);
        objects.next = Some(200);
        assert_eq!(target.check(&session, &objects, |_| None), Unknown);
        objects.next = None;
        objects.truncated = true;
        assert_eq!(target.check(&session, &objects, |_| None), Unknown);
        assert_eq!(target.check(&session, &Page::default(), |_| None), Unknown);
        objects = catalog(&["books"]);
        assert_eq!(target.check(&session, &objects, |_| None), Matched);
        target.column = Some("title");
        assert_eq!(target.check(&session, &objects, |_| None), Unknown);
        assert_eq!(target.check(&session, &objects, |_| Some(&[])), Unknown);
        let columns = [("id".to_string(), String::new())];
        assert_eq!(
            target.check(&session, &objects, |_| Some(&columns)),
            MissingColumn
        );
        assert!(objects.push(vec![None, Some("table".into())]));
        assert_eq!(
            target.check(&session, &objects, |_| Some(&columns)),
            Unknown
        );
        let mut views = catalog(&[]);
        assert!(views.push(vec![Some("books".into()), Some("VIEW".into())]));
        assert_eq!(books().check(&session, &views, |_| None), Unknown);
    }

    #[test]
    fn only_confirmed_database_and_schema_qualifiers_match() {
        let objects = catalog(&["books"]);
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let session = Session::new(source(engine), Grant::None);
            let mut target = books();
            target.catalog = Some("`catalog`");
            target.schema = Some("catalog");
            assert_eq!(target.check(&session, &objects, |_| None), Matched);
            target.schema = Some("other");
            assert_eq!(target.check(&session, &objects, |_| None), Unknown);
            target.schema = None;
            target.catalog = Some("other");
            assert_eq!(target.check(&session, &objects, |_| None), Unknown);
            let mut instance = source(engine);
            instance.database.clear();
            let instance = Session::new(instance, Grant::Data);
            assert_eq!(books().check(&instance, &objects, |_| None), Unknown);
        }
        let postgres = Session::new(source(Engine::Postgres), Grant::None);
        let mut target = books();
        target.catalog = Some("catalog");
        assert_eq!(target.check(&postgres, &objects, |_| None), Matched);
        target.schema = Some("public");
        assert_eq!(target.check(&postgres, &objects, |_| None), Unknown);
        let sqlite = Session::new(source(Engine::Sqlite), Grant::None);
        target.catalog = None;
        assert_eq!(target.check(&sqlite, &objects, |_| None), Unknown);
        target.schema = Some("main");
        assert_eq!(target.check(&sqlite, &objects, |_| None), Matched);
        target.catalog = Some("catalog");
        assert_eq!(target.check(&sqlite, &objects, |_| None), Unknown);
    }

    #[test]
    fn postgres_folds_only_unquoted_names_and_rejects_unresolved_expressions() {
        let session = Session::new(source(Engine::Postgres), Grant::None);
        let objects = catalog(&["books", "Books", "O\"Reilly"]);
        let columns = [("Title".into(), String::new())];
        let mut target = books();
        target.table = "BOOKS";
        target.column = Some("Title");
        assert_eq!(
            target.check(&session, &objects, |name| {
                assert_eq!(name, "books");
                Some(&columns)
            }),
            MissingColumn
        );
        target.table = "\"Books\"";
        target.column = Some("\"Title\"");
        assert_eq!(
            target.check(&session, &objects, |name| {
                assert_eq!(name, "Books");
                Some(&columns)
            }),
            Matched
        );
        target.column = None;
        target.table = "\"O\"\"Reilly\"";
        assert_eq!(target.check(&session, &objects, |_| None), Matched);
        for invalid in [
            "",
            "a.b",
            "\"a\".\"b\"",
            "\"bad",
            "``",
            "${table}",
            "other\n",
        ] {
            target.table = invalid;
            assert_eq!(target.check(&session, &objects, |_| None), Unknown);
        }
    }

    #[test]
    fn case_collisions_and_unknown_mysql_mode_are_not_guessed() {
        let sqlite = Session::new(source(Engine::Sqlite), Grant::None);
        let mysql = Session::new(source(Engine::Mysql), Grant::None);
        let mut target = books();
        let objects = catalog(&["Books"]);
        assert_eq!(target.check(&mysql, &objects, |_| None), Unknown);
        assert_eq!(target.check(&sqlite, &objects, |_| None), Matched);
        let collisions = catalog(&["Books", "books"]);
        assert_eq!(target.check(&mysql, &collisions, |_| None), Ambiguous);
        target.table = "[BOOKS]";
        target.column = Some("Title");
        let columns = [
            ("Title".into(), String::new()),
            ("title".into(), String::new()),
        ];
        assert_eq!(
            target.check(&sqlite, &objects, |_| Some(&columns)),
            Ambiguous
        );
    }

    #[test]
    fn local_checks_never_grant_access_or_accept_closed_or_production_sessions() {
        let objects = catalog(&["books"]);
        let mut target = books();
        target.column = Some("id");
        let columns = [("id".into(), String::new())];
        for grant in [Grant::None, Grant::Metadata, Grant::Data] {
            let session = Session::new(source(Engine::Postgres), grant);
            assert_eq!(
                target.check(&session, &objects, |_| Some(&columns)),
                Matched
            );
            assert_eq!(session.grant(), grant);
            assert_eq!(
                target.check(&session, &objects, |_| {
                    session.close();
                    Some(&columns)
                }),
                Disconnected
            );
            assert_eq!(
                target.check(&session, &objects, |_| Some(&columns)),
                Disconnected
            );
        }
        for engine in [Engine::Postgres, Engine::Elasticsearch, Engine::Redis] {
            let mut profile = source(engine);
            profile.production = engine == Engine::Postgres;
            let session = Session::new(profile, Grant::Data);
            assert_eq!(
                target.check(&session, &objects, |_| Some(&columns)),
                Unknown
            );
        }
    }
}
