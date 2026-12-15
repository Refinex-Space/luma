use crate::Engine;
use anyhow::{Result, bail};

const SQLITE: &str = "SELECT name, upper(type) AS kind, NULL AS \"database\"
    FROM main.sqlite_schema
    WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*'
      AND instr(lower(name), lower(?1)) > 0
    ORDER BY CASE WHEN lower(name)=lower(?1) THEN 0
        WHEN instr(lower(name), lower(?1))=1 THEN 1 ELSE 2 END,
        lower(name), name, kind";

const POSTGRES: &str = "SELECT name, kind, NULL::text AS \"database\" FROM (
        SELECT table_name::text AS name,
            CASE WHEN table_type='VIEW' THEN 'VIEW' ELSE 'TABLE' END AS kind
        FROM information_schema.tables AS objects_in_scope
        WHERE table_schema=current_schema() AND EXISTS (
            SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
            WHERE n.nspname=objects_in_scope.table_schema AND c.relname=objects_in_scope.table_name
            AND pg_catalog.pg_table_is_visible(c.oid)
        )
        UNION ALL
        SELECT DISTINCT routine_name::text, routine_type::text
        FROM information_schema.routines
        WHERE routine_schema=current_schema() AND routine_type IN ('FUNCTION','PROCEDURE')
    ) objects
    WHERE strpos(lower(name), lower($1)) > 0
    ORDER BY CASE WHEN lower(name)=lower($1) THEN 0
        WHEN strpos(lower(name), lower($1))=1 THEN 1 ELSE 2 END,
        lower(name), name COLLATE \"C\", kind";

fn mysql(filter: &str) -> (String, Vec<&str>) {
    // MySQL 5.7 materializes UNION subqueries. Filter each catalog before merging and sorting.
    let catalogs = [
        (
            "SCHEMATA",
            "SCHEMA_NAME",
            "SCHEMA_NAME",
            "'DATABASE'",
            "TRUE",
        ),
        (
            "TABLES",
            "TABLE_SCHEMA",
            "TABLE_NAME",
            "IF(TABLE_TYPE IN ('VIEW','SYSTEM VIEW'), 'VIEW', 'TABLE')",
            "TABLE_TYPE IN ('BASE TABLE','VIEW','SYSTEM VIEW','SYSTEM VERSIONED')",
        ),
        (
            "ROUTINES",
            "ROUTINE_SCHEMA",
            "ROUTINE_NAME",
            "ROUTINE_TYPE",
            "ROUTINE_TYPE IN ('FUNCTION','PROCEDURE')",
        ),
    ];
    let mut bindings = Vec::new();
    let mut branches = Vec::new();
    for (catalog, schema, name, kind, visible) in catalogs {
        let mut scope = String::new();
        let mut pattern = filter;
        if catalog != "SCHEMATA"
            && let Some((database, object)) = filter.split_once('.')
        {
            pattern = object;
            scope =
                format!(" AND LOWER(CONVERT({schema} USING utf8mb4)) COLLATE utf8mb4_bin=LOWER(?)");
            bindings.extend([pattern, database]);
        } else {
            bindings.push(pattern);
        }
        let key = format!("LOWER(CONVERT({name} USING utf8mb4)) COLLATE utf8mb4_bin");
        branches.push(format!("SELECT
            CONVERT({name} USING utf8mb4) COLLATE utf8mb4_bin AS name,
            CONVERT({kind} USING utf8mb4) COLLATE utf8mb4_bin AS kind,
            CONVERT({schema} USING utf8mb4) COLLATE utf8mb4_bin AS db,
            CASE WHEN {key}=needle THEN 0 WHEN LOCATE(needle,{key})=1 THEN 1 ELSE 2 END AS priority
            FROM information_schema.{catalog}
            CROSS JOIN (SELECT LOWER(CONVERT(? USING utf8mb4)) COLLATE utf8mb4_bin AS needle) AS search_term
            WHERE {visible} AND LOCATE(needle,{key})>0{scope}"));
    }
    (
        format!(
            "SELECT name, kind, db AS `database` FROM ({}) AS objects
        ORDER BY priority, LOWER(name), name, db, kind",
            branches.join(" UNION ALL ")
        ),
        bindings,
    )
}

pub(super) fn statement(engine: Engine, filter: &str, cursor: u64) -> Result<(String, Vec<&str>)> {
    let (query, bindings) = match engine {
        Engine::Sqlite => (SQLITE.to_owned(), vec![filter]),
        Engine::Postgres => (POSTGRES.to_owned(), vec![filter]),
        Engine::Mysql | Engine::Mariadb => mysql(filter),
        _ => bail!("Not a SQL data source"),
    };
    Ok((super::catalog(&query, cursor), bindings))
}

#[cfg(test)]
pub(super) mod tests {
    use crate::{Engine, MAX_ROWS, Operation, Page, Risk, Source, sql};
    use anyhow::Result;
    use sqlx::Executor as _;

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
