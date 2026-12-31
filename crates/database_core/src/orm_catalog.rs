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

/// The spelling in the selected catalog, including its original case.
/// This borrows the metadata so it cannot keep a session or a grant alive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ResolvedMapping<'a> {
    pub table: &'a str,
    pub column: Option<&'a str>,
}

impl MappingTarget<'_> {
    /// For local UI use only. Supply the active session's unfiltered catalog and
    /// already available column metadata, never a loader or an Agent result.
    pub fn check<'a>(
        &self,
        session: &Session,
        objects: &'a Page,
        cached_columns: impl FnOnce(&str) -> Option<&'a [(String, String)]>,
    ) -> MappingStatus {
        match self.resolve(session, objects, cached_columns) {
            Ok(_) => MappingStatus::Matched,
            Err(status) => status,
        }
    }

    /// Resolve against a single complete snapshot without starting a lookup.
    pub fn resolve<'a>(
        &self,
        session: &Session,
        objects: &'a Page,
        cached_columns: impl FnOnce(&str) -> Option<&'a [(String, String)]>,
    ) -> Result<ResolvedMapping<'a>, MappingStatus> {
        if !session.active() {
            return Err(MappingStatus::Disconnected);
        }
        let source = session.source();
        if source.production
            || !self.in_scope(source)
            || objects.truncated
            || objects.next.is_some()
            || objects.columns != ["name", "type"]
        {
            return Err(MappingStatus::Unknown);
        }
        let status = self.compare(source.engine, objects, cached_columns);
        if session.active() {
            status
        } else {
            Err(MappingStatus::Disconnected)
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
        objects: &'a Page,
        cached_columns: impl FnOnce(&str) -> Option<&'a [(String, String)]>,
    ) -> Result<ResolvedMapping<'a>, MappingStatus> {
        use MappingStatus::*;
        let table = identifier(engine, self.table).ok_or(Unknown)?;
        let mut found = None;
        for row in &objects.rows {
            let [Some(name), Some(kind)] = row.as_slice() else {
                return Err(Unknown);
            };
            if name.is_empty() || kind.is_empty() {
                return Err(Unknown);
            }
            if same_identifier(engine, &table, name) && found.replace((name, kind)).is_some() {
                return Err(Ambiguous);
            }
        }
        let (name, kind) = found.ok_or(MissingTable)?;
        if !kind.eq_ignore_ascii_case("table") && !kind.eq_ignore_ascii_case("base table") {
            return Err(Unknown);
        }
        // MySQL's lower_case_table_names is not part of the cached metadata.
        if matches!(engine, Engine::Mysql | Engine::Mariadb) && name != &table {
            return Err(Unknown);
        }
        let Some(column) = self.column else {
            return Ok(ResolvedMapping {
                table: name,
                column: None,
            });
        };
        let column = identifier(engine, column).ok_or(Unknown)?;
        let columns = cached_columns(name).ok_or(Unknown)?;
        if columns.is_empty() || columns.iter().any(|(name, _)| name.is_empty()) {
            return Err(Unknown);
        }
        let mut matches = columns
            .iter()
            .filter(|(name, _)| same_identifier(engine, &column, name));
        let (column, _) = matches.next().ok_or(MissingColumn)?;
        if matches.next().is_some() {
            return Err(Ambiguous);
        }
        Ok(ResolvedMapping {
            table: name,
            column: Some(column),
        })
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
    fn navigation_uses_the_actual_names_and_refuses_ambiguous_or_closed_snapshots() {
        let session = Session::new(source(Engine::Sqlite), Grant::None);
        let objects = catalog(&["Books"]);
        let mut target = books();
        let table = target.resolve(&session, &objects, |_| panic!("Table needs no columns"));
        assert!(matches!(
            table,
            Ok(ResolvedMapping {
                table: "Books",
                column: None
            })
        ));
        target.column = Some("[title]");
        let columns = [("Title".to_owned(), "TEXT".to_owned())];
        let column = target.resolve(&session, &objects, |table| {
            assert_eq!(table, "Books");
            Some(&columns)
        });
        assert!(matches!(
            column,
            Ok(ResolvedMapping {
                table: "Books",
                column: Some("Title")
            })
        ));
        let duplicates = [
            ("Title".into(), "TEXT".into()),
            ("title".into(), "INT".into()),
        ];
        assert!(matches!(
            target.resolve(&session, &objects, |_| Some(&duplicates)),
            Err(Ambiguous)
        ));
        assert!(matches!(
            target.resolve(&session, &objects, |_| {
                session.close();
                Some(&columns)
            }),
            Err(Disconnected)
        ));
        assert!(matches!(
            target.resolve(&session, &objects, |_| panic!("Closed session")),
            Err(Disconnected)
        ));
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
