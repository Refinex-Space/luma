use super::*;
use crate::{Actor, Grant, Request, Session, Source, SqlConsole};
use anyhow::Context as _;
use std::{env, path::PathBuf};
use uuid::Uuid;
use zeroize::Zeroizing;

struct Fixture {
    session: Session,
    audit: PathBuf,
    password: Zeroizing<String>,
    table: String,
    parent: String,
}

impl Fixture {
    async fn run(&self, operation: Operation, approved: bool) -> Result<Page> {
        let action = match &operation {
            Operation::TableDesign(plan) => match &plan.change {
                Some(TableChange::Type { .. }) => "change type".into(),
                Some(TableChange::Nullable { nullable, .. }) => format!("nullable={nullable}"),
                Some(TableChange::SetDefault { literal, .. }) => {
                    format!("set default={}", literal.is_some())
                }
                Some(TableChange::AddConstraint { kind, .. }) => format!("add {kind:?}"),
                Some(TableChange::DropConstraint { kind, .. }) => format!("drop {kind:?}"),
                None => "basic".into(),
            },
            Operation::Query(statement) => statement
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned(),
            _ => "read metadata".into(),
        };
        Request::prepare(
            self.session.clone(),
            Actor::User,
            operation,
            self.audit.clone(),
        )
        .await?
        .execute(self.password.clone(), approved)
        .await
        .map_err(|error| error.context(action))
    }

    async fn sql(&self, statement: String) -> Result<Page> {
        self.run(Operation::Query(statement), true).await
    }

    async fn plan(&self, edit: TableEdit) -> Result<Operation> {
        let page = self
            .run(Operation::Describe(self.table.clone()), false)
            .await?;
        let parent = if let TableEdit::Foreign { table, .. } = &edit {
            Some(self.run(Operation::Describe(table.clone()), false).await?)
        } else {
            None
        };
        self.session
            .plan_table_edit(&self.table, &page, edit, parent.as_ref())
    }

    async fn apply(&self, edit: TableEdit) -> Result<Page> {
        let operation = self.plan(edit).await?;
        let Operation::TableDesign(plan) = &operation else {
            bail!("Expected design")
        };
        assert!(!plan.preview().is_empty());
        self.run(operation, true).await
    }
}

async fn mysql_attributes(fixture: &Fixture) -> Result<()> {
    let endpoint = crate::transport::open(fixture.session.source()).await?;
    let mut connection = super::super::open_mysql(&endpoint, &fixture.password).await?;
    let table = format!("props_{}", Uuid::new_v4().simple());
    connection.execute(format!("CREATE TABLE {table}(
        id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
        label VARCHAR(12) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL DEFAULT 'seed' COMMENT 'retain, (this)',
        derived INT GENERATED ALWAYS AS (CHAR_LENGTH(label)) STORED
    ) ENGINE=InnoDB").as_str()).await?;
    let db = Fixture {
        session: fixture.session.clone(),
        audit: fixture.audit.clone(),
        password: fixture.password.clone(),
        table: table.clone(),
        parent: fixture.parent.clone(),
    };
    for (column, data_type) in [("id", "BIGINT"), ("label", "VARCHAR(80)")] {
        db.apply(TableEdit::Type {
            column: column.into(),
            data_type: data_type.into(),
        })
        .await?;
    }
    for (column, data_type) in [("derived", "BIGINT"), ("label", "VARCHAR(3)")] {
        assert!(
            db.plan(TableEdit::Type {
                column: column.into(),
                data_type: data_type.into()
            })
            .await
            .is_err()
        );
    }
    db.sql(format!("INSERT INTO {table}(id) VALUES (NULL)"))
        .await?;
    // With a binary collation the grid can intentionally render this UTF-8 string as a BLOB.
    let seeded: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM {table} WHERE id=1 AND HEX(label)='73656564' AND derived=4"
    ))
    .fetch_one(&mut connection)
    .await?;
    assert_eq!(seeded, 1);
    db.apply(TableEdit::SetDefault {
        column: "label".into(),
        value: None,
    })
    .await?;
    let valid:i64=sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.COLUMNS
        WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND (
          (COLUMN_NAME='id' AND DATA_TYPE='bigint' AND COLUMN_TYPE LIKE '%unsigned%' AND EXTRA LIKE '%auto_increment%')
          OR (COLUMN_NAME='label' AND CHARACTER_MAXIMUM_LENGTH=80 AND COLLATION_NAME='utf8mb4_bin'
              AND IS_NULLABLE='NO' AND COLUMN_DEFAULT IS NULL AND COLUMN_COMMENT='retain, (this)'))")
        .bind(&table).fetch_one(&mut connection).await?;
    assert_eq!(valid, 2);
    Ok(())
}

async fn exercise(engine: Engine, fixture: Option<&str>) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("design.sqlite");
    let (database, port, password) = if let Some(variable) = fixture {
        (
            "luma".into(),
            env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))?.parse()?,
            Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
        )
    } else {
        std::fs::File::create_new(&path)?;
        (path.to_string_lossy().into_owned(), 0, Zeroizing::default())
    };
    let source = Source {
        id: Uuid::new_v4(),
        name: "Design tests".into(),
        route: Default::default(),
        engine,
        database,
        host: "127.0.0.1".into(),
        user: "luma".into(),
        port,
        tls: false.into(),
        ca_cert: String::new(),
        read_only: false,
        production: false,
    };
    let prefix = Uuid::new_v4().simple().to_string();
    let table = format!("items_{prefix}");
    let parent = format!("parent_{prefix}");
    let db = Fixture {
        session: Session::new(source, Grant::Data),
        audit: directory.path().join("audit"),
        password,
        table: table.clone(),
        parent: parent.clone(),
    };
    db.sql(format!("CREATE TABLE {parent}(region INTEGER NOT NULL, code INTEGER NOT NULL, PRIMARY KEY(region, code))")).await?;
    db.sql(format!("CREATE TABLE {table}(id INTEGER NOT NULL, region INTEGER, code INTEGER, title VARCHAR(16) DEFAULT 'kept', cost DECIMAL(8,2))")).await?;
    db.sql(format!("INSERT INTO {parent} VALUES (2, 3)"))
        .await
        .context("seeding the parent")?;
    db.sql(format!(
        "INSERT INTO {table}(id, region, code, cost) VALUES (1, 2, 3, 4.75)"
    ))
    .await
    .context("seeding the table")?;
    let edit_type = |column: &str, data_type: &str| TableEdit::Type {
        column: column.into(),
        data_type: data_type.into(),
    };
    let pending = db.plan(edit_type("title", "VARCHAR(64)")).await?;
    for grant in [Grant::Data, Grant::Metadata] {
        let mut session = db.session.clone();
        session.grant = grant;
        assert!(
            Request::prepare(
                session,
                Actor::Agent {
                    thread: 1,
                    call: Uuid::new_v4()
                },
                pending.clone(),
                db.audit.clone()
            )
            .await
            .is_err()
        );
    }
    assert!(
        Request::prepare(
            db.session.renew(Grant::Data),
            Actor::User,
            pending.clone(),
            db.audit.clone()
        )
        .await
        .is_err()
    );
    assert!(
        Request::prepare(
            db.session.clone(),
            Actor::User,
            pending.clone(),
            db.audit.clone()
        )
        .await?
        .execute_console(db.password.clone(), true, SqlConsole::default())
        .await
        .is_err()
    );
    assert!(db.run(pending.clone(), false).await.is_err());
    db.run(pending, true).await?;
    db.apply(edit_type("cost", "DECIMAL(12,3)")).await?;
    db.apply(TableEdit::Nullable {
        column: "title".into(),
        nullable: false,
    })
    .await?;
    db.sql(format!(
        "INSERT INTO {table}(id, region, code, cost) VALUES (2, 2, 3, 1.5)"
    ))
    .await
    .context("preserving default on type or nullability")?;
    let titles = db
        .sql(format!("SELECT title FROM {table} ORDER BY id"))
        .await?;
    assert_eq!(titles.rows, vec![vec![Some("kept".into())]; 2]);
    assert!(
        db.sql(format!("INSERT INTO {table}(id,title) VALUES (3,NULL)"))
            .await
            .is_err()
    );
    db.apply(TableEdit::Nullable {
        column: "title".into(),
        nullable: true,
    })
    .await?;
    db.apply(TableEdit::SetDefault {
        column: "title".into(),
        value: Some("editor's book".into()),
    })
    .await?;
    db.sql(format!("INSERT INTO {table}(id) VALUES (3)"))
        .await
        .context("setting default")?;
    assert_eq!(
        db.sql(format!("SELECT title FROM {table} WHERE id=3"))
            .await?
            .rows,
        vec![vec![Some("editor's book".into())]]
    );
    db.apply(TableEdit::SetDefault {
        column: "title".into(),
        value: None,
    })
    .await?;
    db.apply(TableEdit::Primary {
        name: "items_pk".into(),
        columns: vec!["id".into()],
    })
    .await?;
    assert!(
        db.sql(format!("INSERT INTO {table}(id,title) VALUES (3,NULL)"))
            .await
            .is_err()
    );
    db.apply(TableEdit::Unique {
        name: "items_unique".into(),
        columns: vec!["region".into(), "cost".into()],
    })
    .await?;
    assert!(
        db.sql(format!(
            "INSERT INTO {table}(id,region,cost,title) VALUES (4,2,4.75,NULL)"
        ))
        .await
        .is_err()
    );
    let foreign = || TableEdit::Foreign {
        name: "items_parent".into(),
        columns: vec!["region".into(), "code".into()],
        table: db.parent.clone(),
        targets: vec!["region".into(), "code".into()],
        on_update: ReferenceAction::Cascade,
        on_delete: ReferenceAction::Restrict,
    };
    match engine {
        Engine::Mysql | Engine::Mariadb => {
            mysql_attributes(&db)
                .await
                .context("preserve MySQL column attributes")?;
            let endpoint = crate::transport::open(db.session.source()).await?;
            let mut connection = super::super::open_mysql(&endpoint, &db.password).await?;
            connection.execute(format!("ALTER TABLE {parent} ADD COLUMN label VARCHAR(20), ADD UNIQUE INDEX prefix_pair(code,label(4))").as_str()).await?;
        }
        Engine::Sqlite => {
            db.sql(format!(
                "CREATE UNIQUE INDEX expression_pair ON {parent}(code, region+1)"
            ))
            .await?;
            db.sql(format!(
                "CREATE UNIQUE INDEX partial_key ON {parent}(code) WHERE region>1"
            ))
            .await?;
        }
        _ => {}
    }
    assert!(
        db.plan(TableEdit::Foreign {
            name: "partial_target".into(),
            columns: vec!["code".into()],
            table: parent.clone(),
            targets: vec!["code".into()],
            on_update: ReferenceAction::Restrict,
            on_delete: ReferenceAction::Restrict
        })
        .await
        .is_err()
    );
    let old = db.plan(foreign()).await?;
    db.sql(format!("ALTER TABLE {parent} ADD COLUMN updated INTEGER"))
        .await?;
    assert!(
        db.run(old, true)
            .await
            .is_err_and(|error| error.is::<Changed>())
    );
    db.apply(foreign()).await?;
    assert!(
        db.sql(format!(
            "INSERT INTO {table}(id,region,code,title) VALUES (4,2,5,NULL)"
        ))
        .await
        .is_err()
    );
    db.sql(format!("UPDATE {parent} SET code=7 WHERE code=3"))
        .await?;
    assert_eq!(
        db.sql(format!("SELECT code FROM {table} WHERE id=1"))
            .await?
            .rows,
        vec![vec![Some("7".into())]]
    );
    let invalid = |expression: &str| TableEdit::Check {
        name: "items_positive".into(),
        expression: expression.to_owned(),
    };
    for expression in [
        "price > 0",
        "id > 0; SELECT 1",
        "id IN (SELECT 1)",
        "random() > id",
    ] {
        assert!(db.plan(invalid(expression)).await.is_err());
    }
    let check = db.plan(invalid("cost >= 0 AND id > 0")).await;
    let mut remove = vec![
        (ConstraintKind::Foreign, "items_parent"),
        (ConstraintKind::Unique, "items_unique"),
        (
            ConstraintKind::Primary,
            if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                "PRIMARY"
            } else {
                "items_pk"
            },
        ),
    ];
    let legacy_mysql = engine == Engine::Mysql
        && db
            .sql("SELECT version()".into())
            .await?
            .rows
            .iter()
            .flatten()
            .flatten()
            .any(|s| s.starts_with("5.7."));
    if !legacy_mysql {
        db.run(check?, true).await?;
        assert!(
            db.sql(format!(
                "INSERT INTO {table}(id,cost,title) VALUES (4,-1,NULL)"
            ))
            .await
            .is_err()
        );
        remove.push((ConstraintKind::Check, "items_positive"));
    } else {
        ensure!(
            check.is_err_and(
                |error| error.to_string() == "The server cannot enforce this constraint"
            ),
            "CHECK was not supported"
        );
    }
    for (kind, name) in remove {
        db.apply(TableEdit::Drop {
            kind,
            name: name.into(),
        })
        .await?;
    }
    let after = db.run(Operation::Describe(table.clone()), false).await?;
    assert!(after.table_constraints(engine).is_empty());
    assert!(
        definition::entries(&after, "column")
            .any(|(name, description)| name == "title" && !description.contains("NOT NULL"))
    );
    db.sql(format!(
        "INSERT INTO {table}(id,region,code,cost,title) VALUES (1,4,5,-1,NULL)"
    ))
    .await
    .context("inserting after dropping constraints")?;
    assert_eq!(
        db.sql(format!("SELECT count(*) FROM {table}")).await?.rows,
        vec![vec![Some("4".into())]]
    );
    if engine == Engine::Postgres {
        let operation = db.plan(edit_type("title", "VARCHAR(96)")).await?;
        let endpoint = crate::transport::open(db.session.source()).await?;
        let mut connection =
            super::super::open_postgres(&endpoint, &db.password, "design tests").await?;
        connection
            .execute(format!("CREATE TABLE child_{prefix} () INHERITS ({table})").as_str())
            .await?;
        assert!(
            db.run(operation, true)
                .await
                .is_err_and(|error| error.is::<Changed>())
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.columns
            WHERE table_schema=current_schema() AND table_name IN ($1,$2)
                AND column_name='title' AND character_maximum_length=64",
        )
        .bind(&table)
        .bind(format!("child_{prefix}"))
        .fetch_one(&mut connection)
        .await?;
        assert_eq!(count, 2);
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_column_changes_and_constraints() -> Result<()> {
    exercise(Engine::Sqlite, None).await
}

#[tokio::test]
#[ignore = "requires script/test-database.mjs"]
async fn live_column_changes_and_constraints() -> Result<()> {
    for (engine, variable) in [
        (Engine::Postgres, "POSTGRES"),
        (Engine::Mysql, "MYSQL"),
        (Engine::Mariadb, "MARIADB"),
    ] {
        exercise(engine, Some(variable))
            .await
            .map_err(|error| anyhow::anyhow!("{engine:?} table designer: {error:#}"))?;
    }
    Ok(())
}
