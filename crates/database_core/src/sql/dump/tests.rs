use super::*;
use crate::{Grant, Operation};
use std::env;
use tempfile::TempDir;

fn source(engine: Engine) -> Source {
    Source {
        id: Uuid::new_v4(),
        name: "SQL file tests".into(),
        route: Default::default(),
        engine,
        database: "luma".into(),
        host: "127.0.0.1".into(),
        user: "luma".into(),
        port: 3306,
        tls: false.into(),
        ca_cert: String::new(),
        read_only: false,
        production: false,
    }
}

fn session(engine: Engine) -> Session {
    Session::new(source(engine), Grant::None)
}

#[tokio::test]
async fn file_approval_is_bound_to_preflight_target_text_and_session() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("file.sql");
    let audit = directory.path().join("audit");
    let session = session(Engine::Mysql);
    let statement = "INSERT INTO `a``b` VALUES ('李尧', X'00ff', 2.30)";
    std::fs::write(&path, format!("\u{feff} SELECT 1;\n{statement};"))?;
    let plan = Script::prepare(session.clone(), path.clone(), audit.clone()).await?;
    assert_eq!(plan.statement_count(), 2);
    assert_eq!(plan.risk(), Risk::Write);
    std::fs::write(&path, "SELECT 2")?;
    assert_eq!(plan.preview(1..2), Some(statement));
    assert_eq!(plan.preview(0..3), None);
    assert!(
        plan.execute(Zeroizing::default(), false, Arc::default())
            .await
            .is_err()
    );
    let plan = Script::prepare(session.clone(), path, audit.clone()).await?;
    session.close();
    assert!(
        plan.execute(Zeroizing::default(), true, Arc::default())
            .await
            .is_err()
    );
    let log = std::fs::read_to_string(audit)?;
    assert!(log.contains("sql-file-declined") && log.contains("sql-file-stopped-0"));
    assert!(!log.contains("李尧") && !log.contains("INSERT"));
    Ok(())
}

#[tokio::test]
async fn ordinary_comments_are_removed_before_preview_and_audit() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("example.sql");
    let audit = directory.path().join("audit");
    let script = "\u{feff} -- heading ; '中文\r\n# more ;\n/* multi\n line */ SELECT/* hello */1; -- hi\n INSERT INTO `q``uote` VALUES ('O''Brien', '李尧'); # end";
    std::fs::write(&path, script)?;
    for engine in [Engine::Mysql, Engine::Mariadb] {
        assert!(
            source(engine)
                .risk(&Operation::Query("SELECT 1 -- hi".to_string()))
                .is_err()
        );
        let plan = Script::prepare(session(engine), path.clone(), audit.clone()).await?;
        assert_eq!(plan.statement_count(), 2);
        assert_eq!(plan.preview(0..1), Some("SELECT 1"));
        assert_eq!(
            plan.preview(1..2),
            Some("INSERT INTO `q``uote` VALUES ('O''Brien', '李尧')")
        );
        let preview = plan.preview(0..2).expect("complete preview");
        assert!(!preview.contains("heading") && !preview.contains("hi"));
        let digest = format!("{:x}", Sha256::digest(preview.as_bytes()));
        assert!(std::fs::read_to_string(&audit)?.contains(&format!("{digest:.16}")));
    }
    Ok(())
}

#[tokio::test]
async fn files_fail_closed_before_dispatch() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("file.sql");
    let audit = directory.path().join("audit");
    let session = session(Engine::Mariadb);
    for rejected in [
        "USE elsewhere",
        "DELIMITER $$",
        "TRUNCATE TABLE a",
        "DROP TABLE a",
        "DELETE FROM a",
        "UPDATE a SET x=1",
        "SET sql_mode=''",
        "INSERT INTO other.a VALUES(1)",
        "ALTER TABLE a RENAME TO other.b",
        "CREATE TABLE x (i int REFERENCES other.a(i))",
        "SELECT 1 INTO OUTFILE 'unsafe'",
        "SELECT 1 /*! INTO OUTFILE 'unsafe' */",
        "/*M! DELETE FROM a */ SELECT 1",
        "CREATE TABLE x (i INT) ENGINE=FEDERATED DEFAULT CHARSET=utf8mb4",
        "CREATE TABLE x (i INT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 DATA DIRECTORY='/tmp'",
        "LOAD DATA LOCAL INFILE 'file' INTO TABLE a",
        "CALL p()",
        "SELECT 'a;b'",
        "SELECT 1 --not-a-comment",
        "SELECT 1 /*+ SET_VAR(foreign_key_checks=OFF) */",
        "/*m! SELECT 1 */ SELECT 2",
        "/* outer /* inner */ SELECT 1 */",
        "/* broken",
        "/* ordinary */ USE other",
        "/* ordinary */ DELIMITER $$",
        "/* ordinary */ SET NAMES latin1",
        "SELECT 1; # hint\n USE other",
        "SELECT 1; -- hint\n DROP TABLE t",
        "SELECT * FROM other/* marker */.t",
        "SELECT @@hostname",
        "SELECT LOAD_FILE('x')",
        "INSERT INTO a VALUES ('x; USE other; SELECT 1')",
        "SELECT 1; COMMIT; SELECT 2",
        "START TRANSACTION",
        "PREPARE s FROM 'DELETE FROM a'",
        "EXECUTE s",
        "CREATE DATABASE test",
        "RENAME TABLE a TO other.a",
        "SELECT * FROM `other` . `a`",
        "INSERT INTO a SELECT * FROM other.a",
        "UPDATE a SET x=2 WHERE id IN (SELECT id FROM other.a)",
        "CREATE TABLE a (id INT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='value'",
        "CREATE TABLE a (id INT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin AS SELECT * FROM other.a",
        "ALTER TABLE a RENAME TO `other`.`a`",
        "DROP TEMPORARY TABLE a",
        "GRANT ALL ON *.* TO unsafe",
        "INSERT IGNORE INTO a VALUES (1)",
    ] {
        std::fs::write(&path, format!("INSERT INTO a VALUES (1); {rejected};"))?;
        assert!(
            Script::prepare(session.clone(), path.clone(), audit.clone())
                .await
                .is_err(),
            "{rejected}"
        );
    }
    std::fs::write(&path, "SELECT 42; SELECT 43; USE other")?;
    let rejected = Script::prepare(session.clone(), path.clone(), audit.clone())
        .await
        .err()
        .expect("invalid third statement");
    assert!(rejected.to_string().contains("3"));
    for (read_only, production) in [(false, true), (true, false)] {
        let source = Source {
            read_only,
            production,
            ..source(Engine::Mysql)
        };
        let session = Session::new(source, Grant::None);
        std::fs::write(
            &path,
            "CREATE TABLE x (i INT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
        )?;
        assert!(
            Script::prepare(session, path.clone(), audit.clone())
                .await
                .is_err()
        );
    }
    std::fs::write(&path, [0xff, 0xfe])?;
    assert!(
        Script::prepare(session.clone(), path.clone(), audit.clone())
            .await
            .is_err()
    );
    std::fs::write(&path, "SELECT 1")?;
    assert!(
        Script::prepare(session.renew(Grant::Data), path.clone(), audit.clone())
            .await
            .is_err()
    );
    let log = std::fs::read_to_string(&audit)?;
    assert!(!log.contains("dispatch"));
    assert!(log.contains("sql-file-denied"));
    let progress = Arc::new(Progress::default());
    progress.cancel();
    assert!(
        export(
            session.clone(),
            None,
            true,
            directory.path().join("new.sql"),
            audit.clone(),
            Zeroizing::default(),
            progress
        )
        .await
        .is_err()
    );
    assert!(!directory.path().join("new.sql").exists());
    assert!(
        export(
            session,
            None,
            true,
            path.clone(),
            audit,
            Zeroizing::default(),
            Arc::default()
        )
        .await
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(path)?, "SELECT 1");
    Ok(())
}

#[test]
fn restricted_ddl_tail_is_local_to_files() -> Result<()> {
    for engine in [Engine::Mysql, Engine::Mariadb] {
        let sql = "CREATE TABLE `q``uote` (\n  `id` int(11) NOT NULL AUTO_INCREMENT,\n  `title` varchar(32) DEFAULT NULL,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=99 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci";
        assert_eq!(script::classify(engine, sql)?, Risk::Schema);
        assert!(
            source(engine)
                .risk(&Operation::Query(sql.to_owned()))
                .is_err()
        );
        assert_eq!(
            script::classify(engine, "INSERT INTO x (j) VALUES (CAST(X'7B7D' AS CHAR))")?,
            Risk::Write
        );
    }
    Ok(())
}

#[test]
fn dumps_signal_both_runner_limits() {
    let mut receipt = Receipt {
        tables: 1,
        rows: 249_999,
        bytes: 64 * 1024 * 1024,
    };
    assert!(!receipt.exceeds_runner_limits());
    receipt.rows += 1;
    assert!(receipt.exceeds_runner_limits());
    receipt.rows = 0;
    receipt.bytes += 1;
    assert!(receipt.exceeds_runner_limits());
}

struct Fixture {
    directory: TempDir,
    session: Session,
    secret: Zeroizing<String>,
}

impl Fixture {
    async fn dump(&self, table: Option<String>, data: bool, name: &str) -> Result<Receipt> {
        let path = self.directory.path();
        export(
            self.session.clone(),
            table,
            data,
            path.join(name),
            path.join("audit"),
            self.secret.clone(),
            Arc::default(),
        )
        .await
    }

    async fn plan(&self, name: &str) -> Result<Script> {
        let path = self.directory.path();
        Script::prepare(self.session.clone(), path.join(name), path.join("audit")).await
    }
}

#[tokio::test]
#[ignore = "requires script/test-database.mjs"]
async fn mysql_and_mariadb_round_trip_and_stop_at_first_error() -> Result<()> {
    for (engine, variable) in [(Engine::Mysql, "MYSQL"), (Engine::Mariadb, "MARIADB")] {
        let whole = env::var_os("LUMA_DATABASE_TEST_DUMP_DATABASE").is_some();
        let source = Source {
            database: if whole {
                "luma_dump".into()
            } else {
                "luma".into()
            },
            port: env::var(format!("LUMA_DATABASE_TEST_{variable}_PORT"))?.parse()?,
            ..source(engine)
        };
        let fixture = Fixture {
            directory: tempfile::tempdir()?,
            session: Session::new(source, Grant::None),
            secret: Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
        };
        let endpoint = crate::transport::open(fixture.session.source()).await?;
        let mut server = open_mysql(&endpoint, &fixture.secret).await?;
        let json_type = if engine == Engine::Mysql {
            "JSON"
        } else {
            "LONGTEXT"
        };
        let wrong_database = Source {
            database: "luma_mismatch".into(),
            ..fixture.session.source().clone()
        };
        assert!(verify_target(&mut server, &wrong_database).await.is_err());
        let wrong = Source {
            engine: if engine == Engine::Mysql {
                Engine::Mariadb
            } else {
                Engine::Mysql
            },
            ..fixture.session.source().clone()
        };
        let wrong = Fixture {
            directory: tempfile::tempdir()?,
            session: Session::new(wrong, Grant::None),
            secret: fixture.secret.clone(),
        };
        std::fs::write(wrong.directory.path().join("wrong.sql"), "SELECT 1")?;
        let action = wrong.plan("wrong.sql").await?;
        assert!(
            action
                .execute(wrong.secret.clone(), true, Arc::default())
                .await
                .is_err()
        );
        let table = "dump`测试";
        let quoted = quote(engine, table)?;
        server
            .execute(
                format!(
                    "CREATE TABLE {quoted} (
            id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
            title VARCHAR(100) CHARACTER SET utf8mb4,
            amount DECIMAL(30,8), bytes VARBINARY(256), event_time TIMESTAMP(6) NULL, score DOUBLE, factor FLOAT, flags BIT(8), content {json_type}
        ) ENGINE=InnoDB AUTO_INCREMENT=14 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci"
                )
                .as_str(),
            )
            .await?;
        server.execute(format!("INSERT INTO {quoted} (title, amount, bytes, event_time) VALUES
            (X'E69D8EE5B0A73B2327405C000A',-12345678901234567890.12345678,X'00FF27','2026-04-01 10:00:00.123456'),
            (NULL,0.0,X'',NULL),('',NULL,NULL,NULL)").as_str()).await?;
        server.execute(format!("UPDATE {quoted} SET score=-3.141592653589793, factor=3.1415927, flags=b'10101100', content=JSON_OBJECT('label', '测试') WHERE id=14").as_str()).await?;
        server.execute("SET SESSION sql_mode=CONCAT_WS(',',NULLIF(@@SESSION.sql_mode,''),'NO_AUTO_VALUE_ON_ZERO')").await?;
        server
            .execute(format!("INSERT INTO {quoted} (id,title) VALUES (0,'zero')").as_str())
            .await?;
        if whole {
            server.execute(format!("CREATE TABLE child(id INT PRIMARY KEY, parent_id INT UNSIGNED, FOREIGN KEY (parent_id) REFERENCES {quoted}(id)) ENGINE=InnoDB").as_str()).await?;
            server.execute("INSERT INTO child VALUES(1,14)").await?;
            server
                .execute("CREATE VIEW outside_dump AS SELECT * FROM child")
                .await?;
        }
        let schema = fixture
            .dump(Some(table.to_owned()), false, "schema.sql")
            .await?;
        assert_eq!((schema.tables, schema.rows), (1, 0));
        assert_eq!(fixture.plan("schema.sql").await?.statement_count(), 1);
        let data = fixture
            .dump((!whole).then(|| table.to_owned()), true, "data.sql")
            .await?;
        assert_eq!(
            (data.tables, data.rows),
            if whole { (2, 5) } else { (1, 4) }
        );
        let plan = fixture.plan("data.sql").await?;
        assert_eq!(plan.statement_count(), data.tables + data.rows);
        if whole {
            server.execute("RENAME TABLE child TO old_child").await?;
        }
        server
            .execute(format!("RENAME TABLE {quoted} TO old_dump").as_str())
            .await?;
        plan.execute(fixture.secret.clone(), true, Arc::default())
            .await?;
        let restored: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM old_dump a JOIN {quoted} b ON a.id=b.id
             WHERE HEX(a.title)<=>HEX(b.title) AND a.amount<=>b.amount AND HEX(a.bytes)<=>HEX(b.bytes) AND a.event_time<=>b.event_time AND a.score<=>b.score AND a.factor<=>b.factor AND a.flags<=>b.flags AND HEX(a.content)<=>HEX(b.content)"
        )).fetch_one(&mut server).await?;
        assert_eq!(restored, 4);
        if whole {
            let child: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM child WHERE parent_id=14")
                .fetch_one(&mut server)
                .await?;
            assert_eq!(child, 1);
        }
        std::fs::write(
            fixture.directory.path().join("fail.sql"),
            format!(
                "INSERT INTO {quoted} (id) VALUES (101); INSERT INTO {quoted} (id) VALUES (101); INSERT INTO {quoted} (id) VALUES (102);"
            ),
        )?;
        let failed = fixture.plan("fail.sql").await?;
        let progress = Arc::new(Progress::default());
        assert!(
            failed
                .execute(fixture.secret.clone(), true, progress.clone())
                .await
                .is_err()
        );
        assert_eq!(progress.completed(), 1);
        let changed: i64 =
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {quoted} WHERE id>=101"))
                .fetch_one(&mut server)
                .await?;
        assert_eq!(changed, 1);
        let progress = Arc::new(Progress::default());
        let cancelled_file = fixture.directory.path().join("cancelled.sql");
        let transfer = export(
            fixture.session.clone(),
            Some(table.to_owned()),
            true,
            cancelled_file.clone(),
            fixture.directory.path().join("audit"),
            fixture.secret.clone(),
            progress.clone(),
        );
        let cancel = async {
            while progress.completed() == 0 {
                tokio::task::yield_now().await;
            }
            progress.cancel();
        };
        let (cancelled, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(transfer, cancel)
        })
        .await?;
        assert!(cancelled.is_err());
        assert!(!cancelled_file.exists());
        server
            .execute("CREATE TABLE dump_limit(data LONGBLOB)")
            .await?;
        server
            .execute("INSERT INTO dump_limit VALUES (REPEAT('x', 12000))")
            .await?;
        assert!(
            fixture
                .dump(Some("dump_limit".into()), true, "oversized.sql")
                .await
                .is_err()
        );
        assert!(!fixture.directory.path().join("oversized.sql").exists());
        server
            .execute(
                "CREATE TABLE file_guard (id INT PRIMARY KEY, title VARCHAR(32)) ENGINE=InnoDB",
            )
            .await?;
        server
            .execute("INSERT INTO file_guard VALUES (1,'before')")
            .await?;
        server
            .execute("CREATE VIEW file_view AS SELECT * FROM file_guard")
            .await?;
        server.execute("CREATE TABLE file_child (id INT PRIMARY KEY, parent INT, FOREIGN KEY (parent) REFERENCES file_guard(id) ON DELETE CASCADE ON UPDATE CASCADE)").await?;
        server
            .execute("INSERT INTO file_child VALUES (1,1)")
            .await?;
        for blocked in [
            "INSERT INTO file_view VALUES (2,'view')",
            "DELETE FROM file_guard WHERE id=1",
            "UPDATE file_guard SET id=2 WHERE id=1",
        ] {
            std::fs::write(fixture.directory.path().join("blocked.sql"), blocked)?;
            assert!(
                fixture
                    .plan("blocked.sql")
                    .await?
                    .execute(fixture.secret.clone(), true, Arc::default())
                    .await
                    .is_err(),
                "{blocked}"
            );
        }
        std::fs::write(
            fixture.directory.path().join("update.sql"),
            "-- ordinary update\nUPDATE file_guard SET title='after' WHERE id=1; # done",
        )?;
        fixture
            .plan("update.sql")
            .await?
            .execute(fixture.secret.clone(), true, Arc::default())
            .await?;
        let title: String = sqlx::query_scalar("SELECT title FROM file_guard WHERE id=1")
            .fetch_one(&mut server)
            .await?;
        assert_eq!(title, "after");
        if env::var_os("LUMA_DATABASE_TEST_DUMP_GLOBAL_SELECT").is_some() {
            std::fs::write(
                fixture.directory.path().join("ordinary.sql"),
                "DELETE FROM file_child WHERE id=1",
            )?;
            fixture
                .plan("ordinary.sql")
                .await?
                .execute(fixture.secret.clone(), true, Arc::default())
                .await?;
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_child")
                .fetch_one(&mut server)
                .await?;
            assert_eq!(rows, 0);
        }
        server.execute("CREATE TRIGGER file_trigger BEFORE INSERT ON file_guard FOR EACH ROW SET NEW.title='triggered'").await?;
        std::fs::write(
            fixture.directory.path().join("trigger.sql"),
            "INSERT INTO file_guard VALUES (3,'original')",
        )?;
        assert!(
            fixture
                .plan("trigger.sql")
                .await?
                .execute(fixture.secret.clone(), true, Arc::default())
                .await
                .is_err()
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_guard")
            .fetch_one(&mut server)
            .await?;
        assert_eq!(count, 1);
        let log = std::fs::read_to_string(fixture.directory.path().join("audit"))?;
        assert!(log.contains("sql-file-stopped-1-") && log.contains("dump-published-table-"));
        let fingerprint = log
            .lines()
            .find_map(|line| {
                line.split_once("sql-file-stopped-1-")
                    .map(|(_, fingerprint)| fingerprint)
            })
            .expect("partial completion audit");
        for stage in ["requested", "approved-dispatch", "dispatch-1", "dispatch-2"] {
            assert!(
                log.contains(&format!("sql-file-{stage}-{fingerprint}")),
                "missing {stage} fingerprint"
            );
        }
        if whole {
            assert!(log.contains("dump-published-database-"));
        }
        assert!(!log.contains("12345678.123") && !log.contains(table));
    }
    Ok(())
}
