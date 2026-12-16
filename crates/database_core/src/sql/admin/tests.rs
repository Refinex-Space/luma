use super::*;
use crate::Operation;
use sqlx::Executor as _;
use std::env;

fn source(engine: Engine, port: u16) -> Source {
    Source {
        id: Uuid::new_v4(),
        name: "admin fixture".into(),
        engine,
        host: "127.0.0.1".into(),
        port,
        user: "luma".into(),
        database: "luma".into(),
        route: Default::default(),
        tls: false.into(),
        ca_cert: String::new(),
        read_only: false,
        production: false,
    }
}

fn column(name: &str) -> Column {
    Column {
        name: name.into(),
        data_type: "BIGINT".into(),
        primary: true,
        required: true,
        auto_increment: true,
    }
}

fn field(name: &str, data_type: &str) -> Column {
    Column {
        name: name.into(),
        data_type: data_type.into(),
        primary: false,
        required: false,
        auto_increment: false,
    }
}

#[test]
fn admin_column_parameters_are_strict_decimal_numbers() -> Result<()> {
    for data_type in [
        "VARCHAR(83)",
        "VARCHAR(16383)",
        "CHAR(255)",
        "DECIMAL(65,30)",
        "DECIMAL(1,0)",
    ] {
        assert!(create_columns(&[field("value", data_type)], 16_383)?.contains(data_type));
    }
    for invalid in [
        "VARCHAR",
        "VARCHAR(0)",
        "VARCHAR(16384)",
        "VARCHAR(65536)",
        "VARCHAR(+16)",
        "VARCHAR( 16)",
        "VARCHAR(３)",
        "VARCHAR(4); DROP TABLE t; --",
        "CHAR(0)",
        "CHAR(256)",
        "CHAR(5,4)",
        "INT(4)",
        "DECIMAL",
        "DECIMAL(1)",
        "DECIMAL(0,0)",
        "DECIMAL(66,2)",
        "DECIMAL(33,31)",
        "DECIMAL(2,3)",
        "DECIMAL(3,-1)",
        "DECIMAL(4,)",
        "DECIMAL(2,1,1)",
    ] {
        assert!(
            create_columns(&[field("value", invalid)], 16_383).is_err(),
            "{invalid}"
        );
    }
    let mut columns: Vec<_> = (1..=128)
        .map(|index| field(&format!("name_{index}"), "CHAR(1)"))
        .collect();
    assert!(create_columns(&columns, 16_383).is_ok());
    columns.push(field("last", "CHAR(1)"));
    assert!(create_columns(&columns, 16_383).is_err());
    Ok(())
}

#[test]
fn admin_names_and_types_cannot_escape_the_statement() -> Result<()> {
    assert_eq!(identifier("测试`表")?, "`测试``表`");
    for name in [
        "",
        "test.table",
        "a\n",
        "a\u{202e}",
        "a\u{200d}",
        "a\\b",
        "a/b",
        "a ",
        "🌟",
    ] {
        assert!(identifier(name).is_err());
    }
    for name in [
        "mysql",
        "SYS",
        "Information_Schema",
        "performance_schema",
        "ndbinfo",
    ] {
        assert!(database_name(name).is_err());
    }
    assert!(identifier(&"表".repeat(65)).is_err());
    let mut injected = column("id");
    injected.data_type = "INT); DROP TABLE users; --".into();
    assert!(create_columns(&[injected], 16_383).is_err());
    assert!(create_columns(&[column("id"), column("ID")], 16_383).is_err());
    assert!(create_columns(&[], 16_383).is_err());
    assert!(create_columns(&[column("id")], 16_383)?.contains("AUTO_INCREMENT"));
    Ok(())
}

#[test]
fn admin_unknown_drop_invalidates_only_the_dropped_database() {
    let timeout = Err(change_error(sqlx::Error::Protocol(
        "lost connection".into(),
    )));
    let rejected = Err(anyhow!(STALE));
    assert!(Action::DropDatabase.database_may_be_dropped(&timeout));
    assert!(
        Action::DropDatabase
            .database_may_be_dropped(&Err(anyhow!(MayHaveApplied(AUDIT_AFTER_DISPATCH))))
    );
    assert!(!Action::DropDatabase.database_may_be_dropped(&Err(anyhow!(AUDIT))));
    assert!(Action::DropDatabase.database_may_be_dropped(&Ok(())));
    assert!(!Action::DropDatabase.database_may_be_dropped(&rejected));
    assert!(!Action::DropTable("items".into()).database_may_be_dropped(&timeout));
    assert!(!Action::EditDatabase.database_may_be_dropped(&Ok(())));
}

#[test]
fn admin_rejects_protected_sources_and_preserves_query_policy() {
    let change = Action::DropDatabase;
    let original = source(Engine::Mysql, 3306);
    for mut target in [original.clone(), source(Engine::Postgres, 5432)] {
        if target.engine == Engine::Mysql {
            target.database = "mysql".into();
        }
        assert!(
            change
                .check(&Session::new(target, Grant::None), Actor::User)
                .is_err()
        );
    }
    let mut production = original.clone();
    production.production = true;
    let mut read_only = original.clone();
    read_only.read_only = true;
    for target in [production, read_only] {
        assert!(
            change
                .check(&Session::new(target, Grant::None), Actor::User)
                .is_err()
        );
    }
    assert!(
        original
            .risk(&Operation::Query("DROP DATABASE luma".into()))
            .is_err()
    );
    let session = Session::new(original, Grant::None);
    for grant in [Grant::None, Grant::Metadata, Grant::Data] {
        let actor = Actor::Agent {
            thread: 1,
            call: Uuid::new_v4(),
        };
        assert!(change.check(&session.renew(grant), actor).is_err());
    }
    session.close();
    assert!(change.check(&session, Actor::User).is_err());
}

#[tokio::test]
async fn admin_audit_distinguishes_targets_without_recording_names() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("audit.log");
    let mut source = source(Engine::Mysql, 3306);
    source.read_only = true;
    let table = "private_table";
    for (database, action) in [
        ("tenant_a", Action::DropTable(table.into())),
        ("tenant_a", Action::DropTable(table.into())),
        ("tenant_b", Action::DropTable(table.into())),
        ("tenant_a", Action::DropTable("another".into())),
        ("tenant_a", Action::TruncateTable(table.into())),
    ] {
        source.database = database.into();
        let session = Session::new(source.clone(), Grant::None);
        assert!(
            inspect(
                session,
                Actor::User,
                action,
                path.clone(),
                Zeroizing::default()
            )
            .await
            .is_err()
        );
    }
    let log = tokio::fs::read_to_string(path).await?;
    assert!(!log.contains(table) && !log.contains("tenant_"));
    let targets = log
        .lines()
        .map(|line| {
            line.split_once("target=")
                .map(|(_, target)| target)
                .context("missing management audit target")
        })
        .collect::<Result<Vec<_>>>()?;
    let [first, repeat, database, other, action] = targets.as_slice() else {
        bail!("missing management requests")
    };
    assert_eq!(first, repeat);
    assert_ne!(first, database);
    assert_ne!(first, other);
    assert_ne!(first, action);
    for action in [
        Action::CreateDatabase,
        Action::CreateTable,
        Action::RenameTable(table.into()),
        Action::CopyTable(table.into(), true),
    ] {
        assert_ne!(
            action.target_digest(&source, "new_a"),
            action.target_digest(&source, "new_b")
        );
    }
    Ok(())
}

struct Fixture {
    session: Session,
    audit: PathBuf,
    secret: Zeroizing<String>,
}

impl Fixture {
    async fn inspect(&self, action: Action) -> Result<Arc<Inspection>> {
        inspect(
            self.session.clone(),
            Actor::User,
            action,
            self.audit.clone(),
            self.secret.clone(),
        )
        .await
    }

    async fn plan(&self, action: Action, name: &str) -> Result<Plan> {
        let inspected = self.inspect(action).await?;
        let (charset, collation) = inspected.defaults();
        inspected.plan(Draft {
            name: name.into(),
            columns: vec![
                column("id"),
                field("label", "VARCHAR(83)"),
                field("code", "CHAR(18)"),
                field("amount", "DECIMAL(19,4)"),
            ],
            charset: charset.into(),
            collation: collation.into(),
        })
    }

    async fn apply(&self, action: Action, name: &str) -> Result<()> {
        let confirmation = action
            .confirmation(self.session.source())
            .unwrap_or_default();
        let plan = self.plan(action.clone(), name).await?;
        assert!(!plan.preview().is_empty());
        plan.execute(self.secret.clone(), confirmation, true)
            .await
            .with_context(|| action.audit_tag())
    }

    async fn database(&self) -> Result<()> {
        let database = "lumaadminfixture";
        let instance = Self {
            session: self.session.database_probe(String::new())?,
            audit: self.audit.clone(),
            secret: self.secret.clone(),
        };
        let invalid = instance.inspect(Action::CreateDatabase).await?;
        assert!(
            invalid
                .plan(Draft {
                    name: database.into(),
                    charset: "utf8mb4; DROP DATABASE x".into(),
                    collation: "utf8mb4_bin".into(),
                    ..Draft::default()
                })
                .is_err()
        );
        instance.apply(Action::CreateDatabase, database).await?;
        let target = Fixture {
            session: self.session.database_probe(database.into())?,
            audit: self.audit.clone(),
            secret: self.secret.clone(),
        };
        let defaults = target.inspect(Action::EditDatabase).await?;
        let collation = if defaults.defaults().1 == "utf8mb4_bin" {
            "utf8mb4_general_ci"
        } else {
            "utf8mb4_bin"
        };
        defaults
            .plan(Draft {
                charset: "utf8mb4".into(),
                collation: collation.into(),
                ..Draft::default()
            })?
            .execute(self.secret.clone(), String::new(), true)
            .await
            .context("alter database")?;
        assert_eq!(
            target.inspect(Action::EditDatabase).await?.defaults().1,
            collation
        );
        let stale = target.plan(Action::DropDatabase, "").await?;
        target.apply(Action::CreateTable, "items").await?;
        for action in [
            Action::DropTable("items".into()),
            Action::RenameTable("items".into()),
        ] {
            assert!(target.inspect(action).await.is_err());
        }
        let denied_copy = target
            .apply(Action::CopyTable("items".into(), true), "items_copy")
            .await;
        assert!(denied_copy.is_err());
        assert_eq!(
            target
                .inspect(Action::DropDatabase)
                .await?
                .visible_objects(),
            1,
            "A missing TRIGGER grant must be detected before creating the destination"
        );
        assert!(
            stale
                .execute(self.secret.clone(), database.into(), true)
                .await
                .is_err()
        );
        let denied = target.plan(Action::DropDatabase, "").await?;
        assert!(
            denied
                .execute(self.secret.clone(), String::from("wrong"), true)
                .await
                .is_err()
        );
        assert_eq!(
            target
                .inspect(Action::DropDatabase)
                .await?
                .visible_objects(),
            1
        );
        target.apply(Action::DropDatabase, "").await?;
        assert!(target.inspect(Action::EditDatabase).await.is_err());
        Ok(())
    }

    async fn case_sensitive_grants(&self) -> Result<()> {
        for (database, table, allowed) in [
            ("admin_case", "target", true),
            ("admin_case", "Target", false),
            ("Admin_case", "target", false),
        ] {
            let session = self.session.database_probe(database.into())?;
            let endpoint = crate::transport::open(session.source()).await?;
            let mut connection = super::super::open_mysql(&endpoint, &self.secret).await?;
            assert_eq!(
                super::super::mysql_can_inspect_triggers(&mut connection, table).await?,
                allowed,
                "grant mismatch on {database}.{table}"
            );
        }
        Ok(())
    }

    async fn tables(&self) -> Result<()> {
        let endpoint = crate::transport::open(self.session.source()).await?;
        let mut connection = super::super::open_mysql(&endpoint, &self.secret).await?;
        let name = format!("adm_{}", Uuid::new_v4().simple());
        let copied = format!("{name}_copy");
        let empty = format!("{name}_empty");
        let renamed = format!("{name}_renamed");
        let view = format!("{name}_view");
        let target = format!("luma.{name}");
        let drop = Action::DropTable(name.clone());
        self.apply(Action::CreateTable, &name).await?;
        let matching: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM information_schema.COLUMNS
            WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND BINARY TABLE_NAME=BINARY ?
            AND ((COLUMN_NAME='label' AND DATA_TYPE='varchar' AND CHARACTER_MAXIMUM_LENGTH=83)
                OR (COLUMN_NAME='code' AND DATA_TYPE='char' AND CHARACTER_MAXIMUM_LENGTH=18)
                OR (COLUMN_NAME='amount' AND DATA_TYPE='decimal' AND NUMERIC_PRECISION=19 AND NUMERIC_SCALE=4))")
            .bind(&name).fetch_one(&mut connection).await?;
        assert_eq!(matching, 3);
        assert!(self.apply(Action::CreateTable, &name).await.is_err());
        connection
            .execute(
                format!("ALTER TABLE {name} ADD derived INT AS (CHAR_LENGTH(label)) STORED")
                    .as_str(),
            )
            .await?;
        connection
            .execute(format!("INSERT INTO {name} (label) VALUES ('test'),(NULL)").as_str())
            .await?;
        connection
            .execute(format!("CREATE VIEW {view} AS SELECT * FROM {name}").as_str())
            .await?;
        assert!(self.inspect(Action::DropTable(view.clone())).await.is_err());
        connection
            .execute(format!("DROP VIEW {view}").as_str())
            .await?;
        for (approved, typed) in [(false, target.clone()), (true, name.clone())] {
            let pending = self.plan(drop.clone(), "").await?;
            assert!(
                pending
                    .execute(self.secret.clone(), typed, approved)
                    .await
                    .is_err()
            );
        }
        self.apply(Action::CopyTable(name.clone(), false), &empty)
            .await?;
        self.apply(Action::CopyTable(name.clone(), true), &copied)
            .await?;
        assert_eq!(count(&mut connection, &empty).await?, 0);
        assert_eq!(count(&mut connection, &copied).await?, 2);
        let value: i32 = sqlx::query_scalar(&format!("SELECT derived FROM {copied} WHERE id=1"))
            .fetch_one(&mut connection)
            .await?;
        assert_eq!(value, 4);
        let trigger = format!("{name}_before");
        let create_trigger = |value: i32| {
            format!(
                "CREATE TRIGGER {trigger} BEFORE UPDATE ON {name} FOR EACH ROW SET NEW.label = '{value}'"
            )
        };
        connection.execute(create_trigger(1).as_str()).await?;
        let before_drop = self.plan(drop.clone(), "").await?;
        let before_rename = self
            .plan(Action::RenameTable(name.clone()), "next_name")
            .await?;
        assert_eq!(before_drop.inspection.triggers(), &[identifier(&trigger)?]);
        assert_eq!(
            before_drop.inspection.triggers(),
            before_rename.inspection.triggers()
        );
        connection
            .execute(format!("DROP TRIGGER {trigger}").as_str())
            .await?;
        connection.execute(create_trigger(2).as_str()).await?;
        for plan in [before_drop, before_rename] {
            assert_eq!(
                plan.execute(self.secret.clone(), target.clone(), true)
                    .await
                    .expect_err("trigger changed")
                    .to_string(),
                STALE
            );
        }
        let stale = self.plan(drop.clone(), "").await?;
        connection
            .execute(format!("ALTER TABLE {name} ADD extra INT").as_str())
            .await?;
        assert_eq!(
            stale
                .execute(self.secret.clone(), target.clone(), true)
                .await
                .expect_err("stale")
                .to_string(),
            STALE
        );
        let other = Self {
            session: self.session.database_probe("luma".into())?,
            audit: self.audit.clone(),
            secret: self.secret.clone(),
        };
        let pending = other.plan(drop.clone(), "").await?;
        other.session.close();
        assert!(
            pending
                .execute(self.secret.clone(), target, true)
                .await
                .is_err()
        );
        self.apply(Action::RenameTable(copied), &renamed).await?;
        self.apply(Action::TruncateTable(renamed.clone()), "")
            .await?;
        assert_eq!(count(&mut connection, &renamed).await?, 0);
        assert_eq!(count(&mut connection, &name).await?, 2);
        self.apply(Action::DropTable(renamed), "").await?;
        self.apply(Action::DropTable(empty), "").await?;
        self.apply(drop, "").await?;
        assert!(count(&mut connection, &name).await.is_err());
        let audit = tokio::fs::read_to_string(&self.audit).await?;
        for status in ["-declined", "-completed", "-rejected", "approved-dispatch"] {
            assert!(audit.contains(status));
        }
        assert!(!audit.contains(&name) && !audit.contains(self.secret.as_str()));
        Ok(())
    }
}

async fn count(connection: &mut MySqlConnection, name: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {name}"))
        .fetch_one(connection)
        .await?)
}

#[tokio::test]
#[ignore = "script/test-database.mjs temporary instances only"]
async fn admin_mysql_and_mariadb() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for (engine, key) in [(Engine::Mysql, "MYSQL"), (Engine::Mariadb, "MARIADB")] {
        let port = env::var(format!("LUMA_DATABASE_TEST_{key}_PORT"))?.parse()?;
        let fixture = Fixture {
            session: Session::new(source(engine, port), Grant::None),
            audit: directory.path().join(format!("{key}.log")),
            secret: Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
        };
        fixture.tables().await.with_context(|| engine.label())?;
        if env::var("LUMA_DATABASE_TEST_TRIGGER_CASE").as_deref() == Ok("1") {
            fixture
                .case_sensitive_grants()
                .await
                .with_context(|| engine.label())?;
        }
        if env::var("LUMA_DATABASE_TEST_ADMIN").as_deref() == Ok("1") {
            fixture.database().await.with_context(|| engine.label())?;
        }
    }
    Ok(())
}
