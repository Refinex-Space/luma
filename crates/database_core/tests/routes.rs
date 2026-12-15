use anyhow::{Context as _, Result, ensure};
use database_core::{
    Actor, Engine, Grant, Operation, Page, Request, Route, Session, Source, SqlConsole,
};
use std::{collections::BTreeSet, env};
use uuid::Uuid;
use zeroize::Zeroizing;

struct Connection {
    audit: tempfile::TempDir,
    session: Session,
    password: Zeroizing<String>,
}

impl Connection {
    fn new(port: u16, route: Route) -> Result<Self> {
        Self::for_engine(Engine::Redis, port, route)
    }

    fn for_engine(engine: Engine, port: u16, route: Route) -> Result<Self> {
        ensure!(
            env::var("LUMA_DATABASE_TEST_ROUTING")? == "isolated",
            "Run script/test-database-routes.mjs"
        );
        let source = Source {
            id: Uuid::new_v4(),
            name: "Local route fixture".into(),
            engine,
            route,
            host: "127.0.0.1".into(),
            port,
            database: if engine.is_sql() {
                "luma".into()
            } else {
                "0".into()
            },
            user: if engine.is_sql() {
                "luma".into()
            } else {
                String::new()
            },
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        Ok(Self {
            audit: tempfile::tempdir()?,
            session: Session::new(source, Grant::None),
            password: Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
        })
    }

    async fn run(&self, operation: Operation) -> Result<Page> {
        let request = Request::prepare(
            self.session.clone(),
            Actor::User,
            operation,
            self.audit.path().join("audit.log"),
        )
        .await?;
        request.execute(self.password.clone(), true).await
    }
}

#[tokio::test]
#[ignore = "Run node script/test-database-routes.mjs"]
async fn live_routes_cluster_slots_catalog_and_allowlist() -> Result<()> {
    let ports = env::var("LUMA_DATABASE_TEST_CLUSTER_PORTS")?
        .split(',')
        .map(str::parse::<u16>)
        .collect::<Result<Vec<_>, _>>()?;
    let [seed, second, third] = ports.as_slice() else {
        anyhow::bail!("Expected three cluster primaries")
    };
    let cluster = Connection::new(
        *seed,
        Route::Cluster {
            peers: format!("127.0.0.1:{second},127.0.0.1:{third}"),
        },
    )?;
    cluster.run(Operation::Test).await?;
    let prefix = Uuid::new_v4().simple().to_string();
    let mut expected = BTreeSet::new();
    // The three hash tags map to Redis slots 15495, 3300 and 7365 respectively.
    for tag in ["a", "b", "c"] {
        let key = format!("{prefix}:{{{tag}}}");
        let value = format!("marker_{tag}");
        cluster
            .run(Operation::Query(format!("SET {key} {value}")))
            .await?;
        for operation in [
            Operation::Query(format!("GET {key}")),
            Operation::Browse {
                object: key.clone(),
                offset: 0,
            },
        ] {
            let result = cluster.run(operation).await?;
            assert!(
                result
                    .rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|cell| cell == &value)
            );
        }
        expected.insert(key);
    }
    for index in 0..140 {
        let key = format!("{prefix}:{{a}}:{index}");
        cluster
            .run(Operation::Query(format!("SET {key} value")))
            .await?;
        expected.insert(key);
    }
    let mut cursor = Some(0u64);
    let mut visited = BTreeSet::new();
    let mut found = BTreeSet::new();
    while let Some(current) = cursor {
        ensure!(
            visited.len() < 64 && visited.insert(current),
            "Invalid or repeated SCAN cursor"
        );
        let page = cluster
            .run(Operation::Catalog {
                filter: format!("{prefix}:*"),
                cursor: current,
            })
            .await?;
        for row in page.rows {
            found.insert(
                row.first()
                    .and_then(Option::as_ref)
                    .context("Missing key")?
                    .clone(),
            );
        }
        cursor = page.next;
    }
    assert!(visited.len() >= 4);
    assert_eq!(found, expected);
    for (filter, regex) in [
        (format!("{prefix}:*"), false),
        (format!("^{prefix}:"), true),
    ] {
        let mut cursor = Some(0);
        let mut primaries = BTreeSet::new();
        found.clear();
        visited.clear();
        while let Some(current) = cursor {
            ensure!(
                visited.len() < 64 && visited.insert(current),
                "Invalid or repeated search cursor"
            );
            primaries.insert(current & 31);
            let page = cluster
                .run(Operation::Search {
                    filter: filter.clone(),
                    cursor: current,
                    regex,
                })
                .await?;
            assert!(!page.truncated);
            for row in page.rows {
                let [Some(name), Some(kind), Some(ttl)] = row.as_slice() else {
                    anyhow::bail!("Incomplete Redis row");
                };
                assert_eq!(kind, "string");
                assert_eq!(ttl, "-1");
                found.insert(name.clone());
            }
            cursor = page.next;
        }
        assert_eq!(primaries, BTreeSet::from([0, 1, 2]));
        assert_eq!(found, expected);
    }
    let missing = Connection::new(
        *seed,
        Route::Cluster {
            peers: format!("127.0.0.1:{second}"),
        },
    )?;
    assert!(missing.run(Operation::Test).await.is_err());
    assert!(
        missing
            .run(Operation::Search {
                filter: prefix.clone(),
                cursor: 0,
                regex: false,
            })
            .await
            .is_err()
    );
    let mut wrong = cluster.session.source().clone();
    wrong.database = "1".into();
    assert!(wrong.validate().is_err());
    assert!(!std::fs::read_to_string(cluster.audit.path().join("audit.log"))?.contains(&prefix));
    Ok(())
}

#[tokio::test]
#[ignore = "Run node script/test-database-routes.mjs with the isolated OpenSSH fixture"]
async fn live_routes_ssh_verifies_host_and_round_trips() -> Result<()> {
    ensure!(
        module_path!() == "database_core::route_tests",
        "Run the test-only library target for isolated host verification"
    );
    ensure!(
        env::var_os("LUMA_DATABASE_TEST_KNOWN_HOSTS").is_some()
            && env::var_os("SSH_AUTH_SOCK").is_some(),
        "Use the isolated agent and test host keys"
    );
    let tunnel = |name: &str| -> Result<Connection> {
        Connection::new(
            6379,
            Route::Ssh {
                host: "127.0.0.1".into(),
                port: env::var(name)?.parse()?,
                user: "luma".into(),
            },
        )
    };
    let known = tunnel("LUMA_DATABASE_TEST_SSH_PORT")?;
    known.run(Operation::Test).await?;
    let key = Uuid::new_v4().simple().to_string();
    known
        .run(Operation::Query(format!("SET {key} ssh-marker")))
        .await?;
    let result = known.run(Operation::Query(format!("GET {key}"))).await?;
    assert!(
        result
            .rows
            .iter()
            .flatten()
            .flatten()
            .any(|cell| cell == "ssh-marker")
    );
    for (engine, port) in [
        (Engine::Postgres, 5432),
        (Engine::Mysql, 3306),
        (Engine::Mariadb, 3307),
    ] {
        let connection =
            Connection::for_engine(engine, port, known.session.source().route.clone())?;
        verify_sql_tunnel(&connection)
            .await
            .with_context(|| format!("{} SSH transaction", engine.label()))?;
    }
    let mismatched = tunnel("LUMA_DATABASE_TEST_SSH_MISMATCH_PORT")?;
    assert!(mismatched.run(Operation::Test).await.is_err());
    Ok(())
}

async fn verify_sql_tunnel(connection: &Connection) -> Result<()> {
    let console = SqlConsole::default();
    let session = &connection.session;
    let audit = connection.audit.path().join("sql.log");
    let table = format!("tunnel_{}", session.source().id.simple());
    connection.run(Operation::Test).await?;
    connection
        .run(Operation::Query(format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY)"
        )))
        .await?;
    let read = Operation::Query(format!("SELECT count(*) FROM {table}"));
    for commit in [false, true] {
        console
            .begin(session.clone(), connection.password.clone(), audit.clone())
            .await?;
        for operation in [
            Operation::Query(format!("INSERT INTO {table} VALUES (1)")),
            read.clone(),
        ] {
            let query = Request::prepare(
                session.clone(),
                Actor::User,
                operation.clone(),
                audit.clone(),
            )
            .await?;
            let page = query
                .execute_console(connection.password.clone(), true, console.clone())
                .await?;
            if operation == read {
                assert_eq!(page.rows, vec![vec![Some("1".into())]]);
            } else {
                assert_eq!(page.affected, 1);
            }
        }
        assert_eq!(
            connection.run(read.clone()).await?.rows,
            vec![vec![Some("0".into())]]
        );
        console.finish(commit).await?;
        let expected = if commit { "1" } else { "0" };
        assert_eq!(
            connection.run(read.clone()).await?.rows,
            vec![vec![Some(expected.into())]]
        );
    }
    Ok(())
}
