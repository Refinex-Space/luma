use crate::{Engine, Operation};
use anyhow::{Result, bail, ensure};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    All,
    Database,
    Table,
    View,
    Routine,
    Column,
}

const INVALID: &str = "Check the quoted database object name";

fn parts(engine: Engine, filter: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut rest = filter.trim();
    while !rest.is_empty() {
        let Some(quote) = rest.chars().next() else {
            break;
        };
        let quoted = quote == '"'
            || (quote == '`' && engine != Engine::Postgres)
            || (quote == '[' && engine == Engine::Sqlite);
        let value = if quoted {
            let end = if quote == '[' { ']' } else { quote };
            let mut value = String::new();
            rest = rest
                .strip_prefix(quote)
                .ok_or_else(|| anyhow::anyhow!(INVALID))?;
            loop {
                let Some((text, tail)) = rest.split_once(end) else {
                    bail!(INVALID);
                };
                value.push_str(text);
                if let Some(escaped) = tail.strip_prefix(end) {
                    value.push(end);
                    rest = escaped;
                } else {
                    rest = tail.trim_start();
                    break;
                }
            }
            value
        } else {
            let length = rest.find('.').unwrap_or(rest.len());
            let (value, tail) = rest.split_at(length);
            rest = tail;
            value.trim().to_owned()
        };
        ensure!(!value.is_empty() && parts.len() < 4, INVALID);
        parts.push(value);
        if !rest.is_empty() {
            rest = rest
                .strip_prefix('.')
                .ok_or_else(|| anyhow::anyhow!(INVALID))?
                .trim_start();
            ensure!(!rest.is_empty(), INVALID);
        }
    }
    ensure!(!parts.is_empty(), INVALID);
    Ok(parts)
}

fn fuzzy_pattern(needle: &str) -> String {
    let mut pattern = String::from("%");
    for character in needle.chars() {
        if matches!(character, '%' | '_' | '!') {
            pattern.push('!');
        }
        pattern.push(character);
        pattern.push('%');
    }
    pattern
}

struct Catalog {
    from: &'static str,
    name: &'static str,
    kind: &'static str,
    scope: &'static str,
    parent: Option<&'static str>,
    visible: &'static str,
}

fn catalogs(engine: Engine, kind: SearchKind, extended: bool) -> Vec<Catalog> {
    let mut catalogs = Vec::new();
    let mysql = matches!(engine, Engine::Mysql | Engine::Mariadb);
    if mysql && matches!(kind, SearchKind::All | SearchKind::Database) {
        catalogs.push(Catalog {
            from: "information_schema.SCHEMATA",
            name: "SCHEMA_NAME",
            kind: "'DATABASE'",
            scope: "SCHEMA_NAME",
            parent: None,
            visible: "TRUE",
        });
    }
    if matches!(kind, SearchKind::All | SearchKind::Table | SearchKind::View) {
        catalogs.push(if engine == Engine::Sqlite {
            Catalog {
                from: "main.sqlite_schema AS s",
                name: "s.name",
                kind: "upper(s.type)",
                scope: "'main'",
                parent: None,
                visible: "s.type IN ('table','view') AND s.name NOT GLOB 'sqlite_*'",
            }
        } else {
            Catalog {
                from: "information_schema.TABLES",
                name: "TABLE_NAME",
                kind: "CASE WHEN TABLE_TYPE IN ('VIEW','SYSTEM VIEW') THEN 'VIEW' ELSE 'TABLE' END",
                scope: "TABLE_SCHEMA",
                parent: None,
                visible: if mysql {
                    "TABLE_TYPE IN ('BASE TABLE','VIEW','SYSTEM VIEW','SYSTEM VERSIONED')"
                } else {
                    "TRUE"
                },
            }
        });
    }
    if engine != Engine::Sqlite && matches!(kind, SearchKind::All | SearchKind::Routine) {
        catalogs.push(Catalog {
            from: "information_schema.ROUTINES",
            name: "ROUTINE_NAME",
            kind: "ROUTINE_TYPE",
            scope: "ROUTINE_SCHEMA",
            parent: None,
            visible: "ROUTINE_TYPE IN ('FUNCTION','PROCEDURE')",
        });
    }
    if extended && matches!(kind, SearchKind::All | SearchKind::Column) {
        catalogs.push(if engine == Engine::Sqlite {
            Catalog {
                from: "main.sqlite_schema AS s CROSS JOIN pragma_table_xinfo(s.name,'main') AS field",
                name: "field.name",
                kind: "'COLUMN'",
                scope: "'main'",
                parent: Some("s.name"),
                visible: "s.type IN ('table','view') AND s.name NOT GLOB 'sqlite_*' AND field.hidden<>1",
            }
        } else {
            Catalog {
                from: "information_schema.COLUMNS",
                name: "COLUMN_NAME",
                kind: "'COLUMN'",
                scope: "TABLE_SCHEMA",
                parent: Some("TABLE_NAME"),
                visible: "TRUE",
            }
        });
    }
    catalogs
}

struct Statement {
    engine: Engine,
    bindings: Vec<String>,
}

impl Statement {
    fn bind(&mut self, value: &str) -> String {
        self.bindings.push(value.to_owned());
        match self.engine {
            Engine::Postgres => format!("${}", self.bindings.len()),
            Engine::Sqlite => format!("?{}", self.bindings.len()),
            _ => "?".into(),
        }
    }

    fn text(&self, expression: &str) -> String {
        match self.engine {
            Engine::Postgres => format!("({expression})::text"),
            Engine::Sqlite => expression.to_owned(),
            _ => format!("CONVERT({expression} USING utf8mb4) COLLATE utf8mb4_bin"),
        }
    }

    fn branch(
        &mut self,
        catalog: Catalog,
        qualifiers: &[String],
        needle: &str,
        scope: Option<&str>,
        kind: SearchKind,
        extended: bool,
    ) -> Option<String> {
        let postgres = self.engine == Engine::Postgres;
        let mysql = matches!(self.engine, Engine::Mysql | Engine::Mariadb);
        let mut path = vec![catalog.scope];
        if postgres {
            path.push("current_database()");
        }
        if let Some(parent) = catalog.parent {
            path.insert(0, parent);
        }
        if qualifiers.len() > path.len() || (!qualifiers.is_empty() && catalog.kind == "'DATABASE'")
        {
            return None;
        }
        let name = self.text(catalog.name);
        let category = self.text(catalog.kind);
        let namespace = self.text(catalog.scope);
        let parent = self.text(catalog.parent.unwrap_or("NULL"));
        let key = format!("lower({name})");
        let literal = self.bind(needle);
        let literal = self.text(&literal);
        let mut term = format!("lower({literal}) AS needle");
        let position = if mysql {
            format!("LOCATE(needle,{key})")
        } else if postgres {
            format!("strpos({key},needle)")
        } else {
            format!("instr({key},needle)")
        };
        let mut matches = format!("{position}>0");
        if extended && (2..=48).contains(&needle.chars().count()) {
            let pattern = self.bind(&fuzzy_pattern(needle));
            let pattern = self.text(&pattern);
            term.push_str(&format!(",lower({pattern}) AS pattern"));
            matches.push_str(&format!(" OR {key} LIKE pattern ESCAPE '!'"));
        }
        let mut filters = vec![catalog.visible.to_owned(), format!("({matches})")];
        if let Some(scope) = scope {
            let parameter = self.bind(scope);
            let value = self.text(&parameter);
            filters.push(format!("{namespace}={value}"));
        }
        for (value, property) in qualifiers.iter().rev().zip(path) {
            let parameter = self.bind(value);
            let value = self.text(&parameter);
            let property = self.text(property);
            filters.push(format!("lower({property})=lower({value})"));
        }
        match kind {
            SearchKind::Table => filters.push(format!("({category})='TABLE'")),
            SearchKind::View => filters.push(format!("({category})='VIEW'")),
            _ => {}
        }
        let database = match self.engine {
            Engine::Postgres if extended => "current_database()::text".to_owned(),
            Engine::Postgres => "NULL::text".to_owned(),
            Engine::Sqlite => "NULL".to_owned(),
            _ => namespace.clone(),
        };
        let schema = if mysql {
            self.text("NULL")
        } else {
            namespace.clone()
        };
        let active = if postgres {
            if !extended {
                filters.push(format!("{namespace}=current_schema()"));
            } else {
                filters.push(format!("({namespace}=current_schema() OR ({namespace} NOT IN ('pg_catalog','information_schema') AND {namespace} NOT LIKE 'pg_temp_%'))"));
            }
            let mut visible = format!("{namespace}=current_schema()");
            if catalog.scope == "TABLE_SCHEMA" {
                let table = catalog.parent.unwrap_or(catalog.name);
                visible.push_str(&format!(" AND pg_catalog.pg_table_is_visible(pg_catalog.to_regclass(pg_catalog.format('%I.%I',TABLE_SCHEMA,{table})))"));
            }
            if !extended {
                filters.push(visible.clone());
            }
            format!("CASE WHEN {visible} THEN '1' ELSE '0' END")
        } else {
            self.text("'1'")
        };
        let distinct = if catalog.kind == "ROUTINE_TYPE" {
            "DISTINCT"
        } else {
            ""
        };
        let predicates = filters.join(" AND ");
        Some(format!("SELECT {distinct} {name} AS name, {category} AS kind, {database} AS db,
            {schema} AS schema_name, {parent} AS parent_name, {active} AS is_active,
            CASE WHEN {key}=needle THEN 0 WHEN {position}=1 THEN 1 WHEN {position}>0 THEN 2 ELSE 3 END AS priority
            FROM {} CROSS JOIN (SELECT {term}) AS search_term WHERE {predicates}", catalog.from))
    }
}

pub(super) fn statement(engine: Engine, operation: &Operation) -> Result<(String, Vec<String>)> {
    ensure!(engine.is_sql(), "Not a SQL data source");
    let (filter, cursor, kind, scope, extended) = match operation {
        Operation::Search { filter, cursor, .. } => (filter, *cursor, SearchKind::All, None, false),
        Operation::SearchObjects {
            filter,
            cursor,
            kind,
            database,
        } => (filter, *cursor, *kind, database.as_deref(), true),
        _ => bail!("Invalid or oversized request"),
    };
    let parts = parts(engine, filter)?;
    let Some((needle, qualifiers)) = parts.split_last() else {
        bail!(INVALID)
    };
    let mut statement = Statement {
        engine,
        bindings: Vec::new(),
    };
    // MySQL 5.7 materializes UNION subqueries. Filter each catalog before merging and sorting.
    let branches = catalogs(engine, kind, extended)
        .into_iter()
        .filter_map(|catalog| statement.branch(catalog, qualifiers, needle, scope, kind, extended))
        .collect::<Vec<_>>();
    ensure!(!branches.is_empty(), INVALID);
    let (database, extra, order) = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        (
            "`database`",
            "schema_name AS `schema`, parent_name AS parent, is_active AS active",
            "name",
        )
    } else {
        (
            "\"database\"",
            "schema_name AS \"schema\", parent_name AS parent, is_active AS active",
            if engine == Engine::Postgres {
                "name COLLATE \"C\""
            } else {
                "name"
            },
        )
    };
    let extra = if extended {
        format!(", {extra}")
    } else {
        String::new()
    };
    let query = format!(
        "SELECT name, kind, db AS {database}{extra} FROM ({}) AS objects
        ORDER BY priority, lower(name), {order}, db, schema_name, kind, parent_name",
        branches.join(" UNION ALL ")
    );
    Ok((super::catalog(&query, cursor), statement.bindings))
}

#[cfg(test)]
pub(super) mod tests {
    use crate::{Engine, MAX_ROWS, Operation, Page, Risk, Source, sql};
    use anyhow::Result;
    use sqlx::Executor as _;

    use super::SearchKind;

    fn objects(filter: &str, kind: SearchKind, database: Option<&str>) -> Operation {
        Operation::SearchObjects {
            filter: filter.to_owned(),
            cursor: 0,
            kind,
            database: database.map(str::to_owned),
        }
    }

    #[test]
    fn quoted_mysql_and_postgres_paths_are_bound_without_parsing_embedded_dots() -> Result<()> {
        for engine in [Engine::Mysql, Engine::Mariadb, Engine::Postgres] {
            let filter = if engine == Engine::Postgres {
                r#""db"."tenant.a"."order ""details"""."note.9""#
            } else {
                "`tenant.a`.`order ``details```.`note.9`"
            };
            let (sql, bindings) = super::statement(
                engine,
                &objects(filter, SearchKind::Column, Some("tenant.a")),
            )?;
            assert!(bindings.contains(&"tenant.a".to_string()));
            assert!(bindings.contains(&"note.9".to_string()));
            assert!(!sql.contains("tenant.a") && !sql.contains("note.9"));
            if engine != Engine::Postgres {
                assert_eq!(sql.matches('?').count(), bindings.len());
            }
        }
        for filter in ["db..orders", "main.\"未结束", ".table", "table.", "  "] {
            assert!(super::parts(Engine::Sqlite, filter).is_err());
        }
        Ok(())
    }

    async fn find(source: &Source, secret: &str, filter: &str, cursor: u64) -> Result<Page> {
        let operation = Operation::Search {
            filter: filter.to_owned(),
            cursor,
            regex: false,
        };
        assert_eq!(source.risk(&operation)?, Risk::Metadata);
        let page = sql::execute(source, secret, &operation, Risk::Metadata).await?;
        assert_eq!(page.columns, ["name", "kind", "database"]);
        assert!(!page.truncated && !page.editable);
        Ok(page)
    }

    fn row(name: &str, kind: &str, database: Option<&str>) -> Vec<Option<String>> {
        vec![
            Some(name.to_owned()),
            Some(kind.to_owned()),
            database.map(str::to_owned),
        ]
    }

    #[tokio::test]
    async fn sqlite_search_keeps_quoted_dots_spaces_and_escaped_quotes() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            engine: Engine::Sqlite,
            name: "file".into(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: file.path().to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        };
        sql::open_sqlite(&source, true)
            .await?
            .execute(r#"CREATE TABLE "订单.""详情 1" ("金额.税" TEXT)"#)
            .await?;
        for pattern in [r#""订单.""详情 1""#, r#"main."订单.""详情 1""#] {
            assert_eq!(
                find(&source, "", pattern, 0).await?.rows,
                [row(r#"订单."详情 1"#, "TABLE", None)]
            );
        }
        let op = objects(
            r#"main."订单.""详情 1"."金额.税""#,
            SearchKind::Column,
            None,
        );
        assert_eq!(source.risk(&op)?, Risk::Metadata);
        let page = sql::execute(&source, "", &op, Risk::Metadata).await?;
        assert_eq!(
            page.columns,
            ["name", "kind", "database", "schema", "parent", "active"]
        );
        assert_eq!(
            page.rows,
            [vec![
                Some("金额.税".to_owned()),
                Some("COLUMN".to_owned()),
                None,
                Some("main".to_owned()),
                Some(r#"订单."详情 1"#.to_owned()),
                Some("1".to_owned()),
            ]]
        );
        for (filter, kind, count) in [
            ("订详", SearchKind::Table, 1),
            ("订详", SearchKind::View, 0),
            ("金税", SearchKind::All, 1),
            ("金%", SearchKind::All, 0),
            ("金_", SearchKind::All, 0),
        ] {
            let op = objects(filter, kind, None);
            assert_eq!(
                sql::execute(&source, "", &op, Risk::Metadata)
                    .await?
                    .rows
                    .len(),
                count
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_search_ranks_and_paginates_only_literal_name_matches() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            engine: Engine::Sqlite,
            name: "file".into(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: file.path().to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        };
        let mut connection = sql::open_sqlite(&source, true).await?;
        let mut fixture = String::from(
            "CREATE TABLE MatchThis (text TEXT);
            INSERT INTO MatchThis VALUES ('body_only');
            CREATE VIEW MatchThis_view AS SELECT 'body_only' AS marker;
            CREATE TABLE A_MatchThis (id INT);
            CREATE TABLE \"percent%_literal\" (id INT);",
        );
        for index in 0..MAX_ROWS + 1 {
            fixture.push_str(&format!("CREATE TABLE object_{index:03} (id INT);"));
        }
        connection.execute(fixture.as_str()).await?;
        assert_eq!(
            find(&source, "", "matchthis", 0).await?.rows,
            [
                row("MatchThis", "TABLE", None),
                row("MatchThis_view", "VIEW", None),
                row("A_MatchThis", "TABLE", None),
            ]
        );
        assert_eq!(
            find(&source, "", "%_", 0).await?.rows,
            [row("percent%_literal", "TABLE", None)]
        );
        for filter in ["body_only", "' OR 1=1 --"] {
            assert!(find(&source, "", filter, 0).await?.rows.is_empty());
        }
        let first = find(&source, "", "OBJECT_", 0).await?;
        assert_eq!(first.rows.len(), MAX_ROWS);
        assert_eq!(first.next, Some(MAX_ROWS as u64));
        let last = find(&source, "", "OBJECT_", first.next.expect("next page")).await?;
        assert_eq!(
            last.rows,
            [row(&format!("object_{MAX_ROWS:03}"), "TABLE", None)]
        );
        assert_eq!(last.next, None);
        assert!(
            source
                .risk(&Operation::Search {
                    filter: ".*".into(),
                    cursor: 0,
                    regex: true
                })
                .is_err()
        );
        Ok(())
    }

    pub(crate) async fn network(source: &Source, secret: &str, table: &str) -> Result<()> {
        let postgres = source.engine == Engine::Postgres;
        let database = (!postgres).then_some(source.database.as_str());
        let endpoint = crate::transport::open(source).await?;
        let view = format!("{table}_view");
        let procedure = format!("{table}_proc");
        let function = format!("{table}_func");
        let marker = format!("body_{}", source.id.simple());
        let create_view = format!("CREATE VIEW {view} AS SELECT '{marker}' AS marker");
        if postgres {
            let mut connection = sql::open_postgres(&endpoint, secret, "Luma test").await?;
            connection.execute(create_view.as_str()).await?;
            connection.execute(format!("CREATE FUNCTION {function}() RETURNS text LANGUAGE sql AS $$SELECT '{marker}'::text$$").as_str()).await?;
            connection.execute(format!("CREATE FUNCTION {function}(v text) RETURNS text LANGUAGE sql AS $$SELECT v$$").as_str()).await?;
            connection
                .execute(
                    format!(
                        "CREATE PROCEDURE {procedure}() LANGUAGE plpgsql AS $$BEGIN NULL; END$$"
                    )
                    .as_str(),
                )
                .await?;
        } else {
            let mut connection = sql::open_mysql(&endpoint, secret).await?;
            connection.execute(create_view.as_str()).await?;
            connection.execute(format!("CREATE FUNCTION {function}() RETURNS TEXT DETERMINISTIC NO SQL RETURN '{marker}'").as_str()).await?;
            connection
                .execute(
                    format!("CREATE PROCEDURE {procedure}() SELECT '{marker}' AS marker").as_str(),
                )
                .await?;
        }
        let expected = [
            row(table, "TABLE", database),
            row(&function, "FUNCTION", database),
            row(&procedure, "PROCEDURE", database),
            row(&view, "VIEW", database),
        ];
        assert_eq!(
            find(source, secret, &table.to_uppercase(), 0).await?.rows,
            expected
        );
        assert!(find(source, secret, &marker, 0).await?.rows.is_empty());
        if postgres {
            let mut connection = sql::open_postgres(&endpoint, secret, "Luma test").await?;
            connection.execute(format!("DROP VIEW {view}; DROP FUNCTION {function}(); DROP FUNCTION {function}(text); DROP PROCEDURE {procedure}()").as_str()).await?;
        } else {
            let instance = Source {
                database: String::new(),
                ..source.clone()
            };
            assert_eq!(
                find(&instance, secret, &format!("luma.{table}"), 0)
                    .await?
                    .rows,
                expected
            );
            assert!(
                find(&instance, secret, "luma", 0)
                    .await?
                    .rows
                    .contains(&row("luma", "DATABASE", Some("luma")))
            );
            if std::env::var_os("LUMA_DATABASE_TEST_ROUTINES").is_some() {
                let both = [
                    row("target_probe", "TABLE", Some("luma")),
                    row("target_probe", "TABLE", Some("luma_secondary")),
                ];
                assert_eq!(find(&instance, secret, "target_probe", 0).await?.rows, both);
                assert_eq!(
                    find(source, secret, "luma_secondary.target_pro", 0)
                        .await?
                        .rows,
                    [row("target_probe", "TABLE", Some("luma_secondary"))]
                );
            }
            let mut connection = sql::open_mysql(&endpoint, secret).await?;
            for command in [
                format!("DROP VIEW {view}"),
                format!("DROP FUNCTION {function}"),
                format!("DROP PROCEDURE {procedure}"),
            ] {
                connection.execute(command.as_str()).await?;
            }
        }
        Ok(())
    }
}
