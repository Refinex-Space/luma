use anyhow::{Context as _, Result, ensure};
use database_core::{Actor, Engine, Grant, Operation, Request, Session, Source, TlsMode};
use std::env;
use uuid::Uuid;
use zeroize::Zeroizing;

enum Expected {
    Connected,
    Rejected,
    Error(&'static str),
}

async fn probe(source: &Source, password: &Zeroizing<String>, expected: Expected) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let request = Request::prepare(
        Session::new(source.clone(), Grant::None),
        Actor::User,
        Operation::Test,
        directory.path().join("audit.log"),
    )
    .await?;
    let result = request.execute(password.clone(), false).await;
    if let Err(error) = &result {
        ensure!(
            !format!("{error:#}").contains(password.as_str()),
            "Credential leaked"
        );
    }
    match expected {
        Expected::Connected => {
            result?;
        }
        Expected::Rejected => ensure!(result.is_err(), "Unexpectedly accepted connection"),
        Expected::Error(category) => {
            let error = result.expect_err("Unexpectedly accepted connection");
            ensure!(
                error.to_string().contains(category),
                "Expected {category} rejection, received {error}"
            );
        }
    }
    Ok(())
}

async fn verify(engine: Engine, port: &str) -> Result<()> {
    ensure!(env::var("LUMA_DATABASE_TEST_TLS")? == "isolated");
    let password = Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
    ensure!(!password.is_empty());
    let mut source = Source {
        route: Default::default(),
        id: Uuid::new_v4(),
        name: "TLS fixture".into(),
        engine,
        host: "localhost".into(),
        port: env::var(port)?.parse()?,
        user: if engine == Engine::Mysql {
            "luma".into()
        } else {
            String::new()
        },
        database: String::new(),
        tls: TlsMode::VerifyIdentity,
        ca_cert: env::var("LUMA_DATABASE_TEST_TRUSTED_CA")?,
        read_only: true,
        production: false,
    };
    probe(&source, &password, Expected::Connected)
        .await
        .context("trusted localhost")?;
    let invalid = Zeroizing::new(Uuid::new_v4().to_string());
    probe(&source, &invalid, Expected::Error("Authentication"))
        .await
        .context("invalid password")?;
    let unrelated = env::var("LUMA_DATABASE_TEST_UNRELATED_CA")?;
    let trusted = std::mem::replace(&mut source.ca_cert, unrelated.clone());
    probe(&source, &password, Expected::Error("TLS"))
        .await
        .context("unrelated root")?;

    // The leaf has a localhost DNS SAN but no IP SAN. Both addresses reach the same listener.
    source.ca_cert = trusted;
    source.host = "127.0.0.1".into();
    probe(&source, &password, Expected::Error("TLS"))
        .await
        .context("incorrect identity")?;
    if engine == Engine::Mysql {
        source.tls = TlsMode::VerifyCa;
        probe(&source, &password, Expected::Connected)
            .await
            .context("CA-only with mismatched host")?;
        source.ca_cert = unrelated;
        probe(&source, &password, Expected::Error("TLS"))
            .await
            .context("CA-only with unrelated root")?;
        source.ca_cert.clear();
        for mode in [TlsMode::Required, TlsMode::Preferred] {
            source.tls = mode;
            probe(&source, &password, Expected::Connected)
                .await
                .context("encrypted without CA verification")?;
        }
    } else {
        source.host = "localhost".into();
        source.user = "default".into();
        source.database = "1".into();
        probe(&source, &password, Expected::Connected)
            .await
            .context("ACL and DB 1")?;
        source.database = "999".into();
        probe(&source, &password, Expected::Error("Redis rejected"))
            .await
            .context("invalid database")?;
        source.database.clear();
        source.user.clear();
        source.port = env::var("LUMA_DATABASE_TEST_REDIS_PLAIN_PORT")?.parse()?;
        probe(&source, &password, Expected::Rejected)
            .await
            .context("TLS on plaintext listener")?;
    }

    // A plaintext retry would authenticate successfully, so a silent downgrade fails this test.
    source.tls = TlsMode::Disabled;
    source.ca_cert.clear();
    probe(&source, &password, Expected::Connected)
        .await
        .context("plaintext control")
}

#[tokio::test]
#[ignore = "requires node script/test-database-tls.mjs"]
async fn live_routes_tls_redis() -> Result<()> {
    verify(Engine::Redis, "LUMA_DATABASE_TEST_REDIS_PORT").await
}

#[tokio::test]
#[ignore = "requires node script/test-database-tls.mjs"]
async fn live_routes_tls_mysql() -> Result<()> {
    verify(Engine::Mysql, "LUMA_DATABASE_TEST_MYSQL_PORT").await
}
