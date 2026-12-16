use super::{
    Duration, Instant, MultiplexedConnection, Operation, Page, Result, Risk, Value, bail, browse,
    cmd, ensure, length_command, open_connection, slot, valid_key,
};
use crate::{
    Actor, CAPACITY, Engine, MAX_CELL, Request, Route, Session, audit, transport::Endpoint,
};
use anyhow::{Context as _, anyhow};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::time::timeout;
use uuid::Uuid;
use zeroize::Zeroizing;

const STALE: &str = "Redis key changed or expired. Reload before editing";
const TARGET_EXISTS: &str = "A key with that name already exists";
const INVALID: &str = "Invalid change for this Redis key";
const INVALID_FIELD: &str = "Enter a new field or member name";
const READ_ONLY: &str = "This data source is read-only";
const LIMITED: &str = "Binary or incomplete Redis preview. Editing is unavailable";
const WATCH_DENIED: &str = "Redis WATCH unavailable. This key is read-only";
const AUDIT: &str = "Cannot write database audit log";
const UNKNOWN: &str = "Write outcome unknown. Refresh before retrying";
const DENIED: &str = "Database permission denied";
const CONFIRM: &str = "Enter the exact Redis key to confirm deletion";
const BUSY: &str = "Too many active database requests";
const EXPIRED_FIELD: &str = "Cannot replace a hash field with its own expiration";
const FAILED: &str = "Redis rejected the change. Check permissions and reload";
const TIMEOUT: Duration = Duration::from_secs(15);

struct Watch {
    connection: MultiplexedConnection,
    _route: Endpoint,
}

pub struct Inspection {
    request: Request,
    key: String,
    page: Page,
    length: u64,
    ttl: Option<Duration>,
    observed: Instant,
    read_only: Option<&'static str>,
    watch: Mutex<Option<Watch>>,
}

pub enum Change {
    Update { row: usize, value: String },
    Insert { field: String, value: String },
    Remove(usize),
    Expire(u32),
    Persist,
    Rename(String),
    Delete,
}

pub struct Plan {
    inspection: Arc<Inspection>,
    command: &'static str,
    arguments: Vec<String>,
    preview: String,
    deleting: bool,
}

fn valid_text(value: &str) -> bool {
    value.len() <= MAX_CELL
        && !value.chars().any(|character| {
            (character.is_control() && !matches!(character, '\n' | '\t'))
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn server_version(info: &str) -> Option<(u32, u32, u32)> {
    let mut parts = info
        .lines()
        .find_map(|line| line.strip_prefix("redis_version:"))?
        .split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

async fn version(connection: &mut MultiplexedConnection) -> Result<(u32, u32, u32)> {
    let info: String = cmd("INFO").arg("server").query_async(connection).await?;
    server_version(&info).context(FAILED)
}

pub async fn inspect(
    session: Session,
    actor: Actor,
    key: String,
    path: PathBuf,
    secret: Zeroizing<String>,
) -> Result<Arc<Inspection>> {
    if actor != Actor::User || session.source().engine != Engine::Redis {
        audit(
            &path,
            Uuid::new_v4(),
            &session,
            actor,
            Some(Risk::Read),
            "redis-key-denied",
        )
        .await
        .map_err(|_| anyhow!(AUDIT))?;
        bail!(DENIED);
    }
    let request = Request::prepare(session, actor, Operation::Describe(key.clone()), path).await?;
    let _permit = CAPACITY.try_acquire().map_err(|_| anyhow!(BUSY))?;
    request.record("redis-key-inspect").await?;
    request.session.check(actor, Risk::Read)?;
    let source = request.session.source();
    let mut read_only = (source.production || source.read_only).then_some(READ_ONLY);
    let mut watch = None;
    let mut length = 0;
    let mut milliseconds = 0i64;
    let mut observed = Instant::now();
    let result = timeout(TIMEOUT, async {
        let (route, mut connection) = open_connection(source, &secret, request.operation()).await?;
        // Keep a private connection from before the first read through EXEC. An
        // intervening delete/recreate must fail even if all visible bytes match.
        if read_only.is_none()
            && !matches!(
                cmd("WATCH")
                    .arg(&key)
                    .query_async::<Value>(&mut connection)
                    .await,
                Ok(Value::Okay)
            )
        {
            read_only = Some(WATCH_DENIED);
        }
        let page = browse(&mut connection, &key, Some(0)).await?;
        let kind = page.redis_type.as_deref().context(STALE)?;
        observed = Instant::now();
        (length, milliseconds) = redis::pipe()
            .cmd(length_command(kind)?)
            .arg(&key)
            .cmd("PTTL")
            .arg(&key)
            .query_async(&mut connection)
            .await?;
        ensure!(milliseconds >= -1 && milliseconds != 0, STALE);
        let displayed = match kind {
            "string" => page
                .rows
                .first()
                .and_then(|row| row.first())
                .and_then(Option::as_ref)
                .map_or(0, String::len),
            "stream" => page
                .rows
                .iter()
                .filter_map(|row| row.first())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            _ => page.rows.len(),
        };
        if page.truncated
            || page.next.is_some()
            || displayed as u64 != length
            || page.binary_cells.iter().flatten().any(|&binary| binary)
            || page
                .rows
                .iter()
                .flatten()
                .any(|value| value.as_deref().is_none_or(|text| !valid_text(text)))
            || !valid_text(&key)
        {
            read_only = Some(LIMITED);
        }
        if read_only.is_none() {
            watch = Some(Watch {
                connection,
                _route: route,
            });
        }
        Ok(page)
    })
    .await;
    if let Ok(Err(error)) = &result
        && matches!(
            error.to_string().as_str(),
            "Redis key no longer exists" | STALE
        )
    {
        request.record("redis-key-stale").await?;
        bail!(STALE);
    }
    let page = request.finish_result(result).await?;
    Ok(Arc::new(Inspection {
        request,
        key,
        page,
        length,
        ttl: u64::try_from(milliseconds).ok().map(Duration::from_millis),
        observed,
        read_only,
        watch: Mutex::new(watch),
    }))
}

impl Inspection {
    pub fn page(&self) -> &Page {
        &self.page
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn ttl(&self) -> Option<Duration> {
        self.ttl
            .map(|remaining| remaining.saturating_sub(self.observed.elapsed()))
    }

    pub fn read_only_reason(&self) -> Option<&'static str> {
        self.read_only
            .or_else(|| self.ttl().is_some_and(|ttl| ttl.is_zero()).then_some(STALE))
    }

    fn check(&self) -> Result<()> {
        let session = &self.request.session;
        session.check(Actor::User, Risk::Write)?;
        if let Some(reason) = self.read_only_reason() {
            bail!(reason);
        }
        ensure!(
            !session.source().production && !session.source().read_only,
            READ_ONLY
        );
        Ok(())
    }

    pub fn plan(self: &Arc<Self>, change: Change) -> Result<Plan> {
        self.check()?;
        let kind = self.page.redis_type.as_deref().context(INVALID)?;
        let row_at = |index| {
            self.page
                .rows
                .get(index)
                .map(Vec::as_slice)
                .context(INVALID)
        };
        let field_at = |index| -> Result<&str> {
            row_at(index)?
                .first()
                .and_then(Option::as_deref)
                .context(INVALID)
        };
        let score = |value: String| -> Result<String> {
            ensure!(
                value.parse::<f64>().is_ok_and(f64::is_finite),
                "Enter a finite Redis score"
            );
            Ok(value)
        };
        let (command, extra) =
            match change {
                Change::Update { row, value } => {
                    let current = row_at(row)?
                        .last()
                        .and_then(Option::as_deref)
                        .context(INVALID)?;
                    ensure!(current != value, "Value is unchanged");
                    match kind {
                        "string" => ("SET", vec![value, "XX".into(), "KEEPTTL".into()]),
                        "list" => ("LSET", vec![row.to_string(), value]),
                        "hash" => ("HSET", vec![field_at(row)?.into(), value]),
                        "zset" => (
                            "ZADD",
                            vec!["XX".into(), score(value)?, field_at(row)?.into()],
                        ),
                        _ => bail!(INVALID),
                    }
                }
                Change::Insert { field, value } => {
                    if matches!(kind, "hash" | "set" | "zset") {
                        ensure!(!field.is_empty() && !self.page.rows.iter().any(|row|
                        row.first().and_then(Option::as_ref) == Some(&field)), INVALID_FIELD);
                    }
                    match kind {
                        "hash" => ("HSETNX", vec![field, value]),
                        "list" => ("RPUSHX", vec![value]),
                        "set" => ("SADD", vec![field]),
                        "zset" => ("ZADD", vec!["NX".into(), score(value)?, field]),
                        "stream" if !field.is_empty() => {
                            ("XADD", vec!["NOMKSTREAM".into(), "*".into(), field, value])
                        }
                        _ => bail!(INVALID),
                    }
                }
                Change::Remove(row) => {
                    let command = match kind {
                        "hash" => "HDEL",
                        "set" => "SREM",
                        "zset" => "ZREM",
                        "stream" => "XDEL",
                        _ => bail!(INVALID),
                    };
                    (command, vec![field_at(row)?.into()])
                }
                Change::Expire(seconds) => {
                    ensure!(
                        (1..=i32::MAX as u32).contains(&seconds),
                        "Enter 1 to 2147483647 seconds"
                    );
                    ("EXPIRE", vec![seconds.to_string()])
                }
                Change::Persist if self.ttl.is_some() => ("PERSIST", vec![]),
                Change::Rename(name) => {
                    ensure!(
                        valid_key(&name) && name != self.key,
                        "Enter a different valid Redis key"
                    );
                    ensure!(
                        !matches!(self.request.session.source().route, Route::Cluster { .. })
                            || slot(&self.key) == slot(&name),
                        "Redis Cluster rename requires the same hash slot"
                    );
                    ("RENAMENX", vec![name])
                }
                Change::Delete => ("DEL", vec![]),
                _ => bail!(INVALID),
            };
        let deleting = matches!(command, "DEL" | "HDEL" | "SREM" | "ZREM" | "XDEL");
        let arguments = std::iter::once(self.key.clone())
            .chain(extra)
            .collect::<Vec<_>>();
        let mut preview = command.to_owned();
        for argument in &arguments {
            ensure!(
                valid_text(argument),
                "Use text up to 16384 bytes without control characters"
            );
            preview.push(' ');
            preview.push_str(&serde_json::to_string(argument)?);
        }
        Ok(Plan {
            inspection: self.clone(),
            command,
            arguments,
            preview,
            deleting,
        })
    }
}

impl Plan {
    pub fn preview(&self) -> &str {
        &self.preview
    }

    pub fn confirmation(&self) -> Option<&str> {
        self.deleting.then_some(&self.inspection.key)
    }

    pub async fn execute(self, confirmation: String, approved: bool) -> Result<()> {
        let id = Uuid::new_v4();
        let request = &self.inspection.request;
        let valid = self.confirmation().is_none_or(|key| key == confirmation);
        let status = if !approved {
            "declined"
        } else if !valid {
            "denied"
        } else {
            "requested"
        };
        audit(
            &request.audit,
            id,
            &request.session,
            Actor::User,
            Some(Risk::Write),
            &format!("redis-key-{status} {}", self.command),
        )
        .await
        .map_err(|_| anyhow!(AUDIT))?;
        ensure!(approved, "Change not approved");
        ensure!(valid, CONFIRM);
        tokio::spawn(self.dispatch(id))
            .await
            .map_err(|_| anyhow!(UNKNOWN))?
    }

    async fn dispatch(self, id: Uuid) -> Result<()> {
        let request = &self.inspection.request;
        let record = |status| {
            audit(
                &request.audit,
                id,
                &request.session,
                Actor::User,
                Some(Risk::Write),
                status,
            )
        };
        let _permit = CAPACITY.try_acquire().map_err(|_| anyhow!(BUSY))?;
        record("approved-dispatch")
            .await
            .map_err(|_| anyhow!(AUDIT))?;
        let mut sent = false;
        let result = timeout(TIMEOUT, self.apply(&mut sent)).await;
        let outcome = match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error))
                if matches!(
                    error.to_string().as_str(),
                    STALE | TARGET_EXISTS | EXPIRED_FIELD | "Database session closed"
                ) =>
            {
                Err(error)
            }
            Ok(Err(error))
                if error
                    .downcast_ref::<redis::RedisError>()
                    .is_some_and(|error| error.code() == Some("NOPERM")) =>
            {
                Err(anyhow!(DENIED))
            }
            _ if sent => Err(anyhow!(UNKNOWN)),
            _ => Err(anyhow!(FAILED)),
        };
        let status = match &outcome {
            Ok(()) => "succeeded",
            Err(error) if error.to_string() == UNKNOWN => "unknown",
            Err(_) => "failed",
        };
        record(status)
            .await
            .map_err(|_| anyhow!("Audit failed after dispatch. Refresh before retrying"))?;
        outcome
    }

    async fn apply(&self, sent: &mut bool) -> Result<()> {
        let inspection = &self.inspection;
        inspection.check()?;
        let mut watch = inspection
            .watch
            .lock()
            .map_err(|_| anyhow!(STALE))?
            .take()
            .context(STALE)?;
        let connection = &mut watch.connection;
        let key = &inspection.key;
        let (kind, ttl): (String, i64) = redis::pipe()
            .cmd("TYPE")
            .arg(key)
            .cmd("PTTL")
            .arg(key)
            .query_async(connection)
            .await?;
        ensure!(
            inspection.page.redis_type.as_ref() == Some(&kind) && (ttl == -1 || ttl > 0),
            STALE
        );
        // Before Redis 6.0.9 WATCH did not abort on expiration. A command
        // that creates missing keys could resurrect one while EXEC is in flight.
        if ttl > 0 && matches!(self.command, "HSET" | "HSETNX" | "SADD" | "ZADD") {
            match cmd("PEXPIRETIME")
                .arg(key)
                .query_async::<i64>(connection)
                .await
            {
                Ok(deadline) => ensure!(deadline > 0, STALE),
                Err(_) => ensure!(version(connection).await? >= (6, 0, 9), FAILED),
            }
        }
        if self.command == "HSET" {
            // HSET clears field-level expiration (Redis 7.4+). Only replace
            // persistent fields; missing ACLs must not be treated as no expiry.
            let field = self.arguments.get(1).context(INVALID)?;
            let result = cmd("HPTTL")
                .arg(key)
                .arg("FIELDS")
                .arg(1)
                .arg(field)
                .query_async::<Vec<i64>>(connection)
                .await;
            match result {
                Ok(ttls) => ensure!(ttls == [-1], EXPIRED_FIELD),
                Err(error)
                    if error.code() == Some("ERR")
                        && error
                            .detail()
                            .is_some_and(|reason| reason.starts_with("unknown command")) =>
                {
                    ensure!(version(connection).await? < (7, 4, 0), FAILED);
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Do not pipeline MULTI with the write: ACLs might allow the latter
        // and reject the former, executing a write outside the transaction.
        ensure!(
            matches!(
                cmd("MULTI").query_async::<Value>(connection).await?,
                Value::Okay
            ),
            FAILED
        );
        let queued = cmd(self.command)
            .arg(&self.arguments)
            .query_async::<Value>(connection)
            .await?;
        ensure!(
            matches!(queued, Value::SimpleString(status) if status == "QUEUED"),
            FAILED
        );
        inspection.check()?;
        *sent = true;
        let response: Value = cmd("EXEC").query_async(connection).await?;
        if response == Value::Nil {
            bail!(STALE);
        }
        let Value::Array(values) = response else {
            bail!(UNKNOWN)
        };
        let [result] = values.as_slice() else {
            bail!(UNKNOWN)
        };
        match (self.command, result) {
            ("RENAMENX", Value::Int(0)) => bail!(TARGET_EXISTS),
            ("HSET" | "ZADD", Value::Int(0)) => {}
            ("SET" | "LSET", Value::Okay) => {}
            ("XADD", Value::BulkString(_)) => {}
            (_, Value::Int(value)) if *value > 0 => {}
            (_, Value::Int(0) | Value::Nil) => bail!(STALE),
            _ => bail!(UNKNOWN),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Grant, Source,
        redis_driver::{connect, execute, tabulate, tests::redis_source},
    };
    use std::env;

    #[test]
    fn watch_must_cover_server_side_expiration() {
        for (version, safe) in [
            ("5.0.12", false),
            ("6.0.8", false),
            ("6.0.9", true),
            ("6.2.1", true),
            ("7.4.11", true),
            ("unknown", false),
        ] {
            let info = format!("# Server\r\nredis_version:{version}\r\n");
            assert_eq!(server_version(&info).is_some_and(|v| v >= (6, 0, 9)), safe);
        }
    }

    #[test]
    fn binary_previews_cannot_be_confused_with_literal_text() -> Result<()> {
        let page = tabulate(
            &["Value"],
            &[
                Value::BulkString(vec![255]),
                Value::BulkString(b"base64:/w==".to_vec()),
            ],
        )?;
        assert_eq!(page.binary_cells, vec![vec![true], vec![false]]);
        Ok(())
    }

    struct Fixture {
        source: Source,
        secret: Zeroizing<String>,
        audit: tempfile::TempDir,
    }

    impl Fixture {
        fn new(source: Source) -> Result<Self> {
            Ok(Self {
                source,
                secret: Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?),
                audit: tempfile::tempdir()?,
            })
        }

        fn local() -> Result<Self> {
            let mut source = redis_source(env::var("LUMA_DATABASE_TEST_REDIS_PORT")?.parse()?);
            source.database = "13".into();
            Self::new(source)
        }

        async fn inspect(&self, key: &str) -> Result<Arc<Inspection>> {
            inspect(
                Session::new(self.source.clone(), Grant::None),
                Actor::User,
                key.to_owned(),
                self.audit.path().join("audit.log"),
                self.secret.clone(),
            )
            .await
        }

        async fn apply(&self, key: &str, change: Change) -> Result<()> {
            self.inspect(key)
                .await?
                .plan(change)?
                .execute(key.to_owned(), true)
                .await
        }
    }

    fn replace(value: &str) -> Change {
        Change::Update {
            row: 0,
            value: value.to_owned(),
        }
    }

    fn insert(field: &str, value: &str) -> Change {
        Change::Insert {
            field: field.to_owned(),
            value: value.to_owned(),
        }
    }

    #[tokio::test]
    async fn local_user_only_before_network_access() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let log = directory.path().join("audit.log");
        let session = Session::new(redis_source(1), Grant::Data);
        let actor = Actor::Agent {
            thread: 2,
            call: Uuid::new_v4(),
        };
        let result = inspect(
            session,
            actor,
            "private".into(),
            log.clone(),
            Zeroizing::default(),
        )
        .await;
        assert_eq!(
            result.err().context("Agent read allowed")?.to_string(),
            DENIED
        );
        let contents = std::fs::read_to_string(log)?;
        assert!(contents.contains("redis-key-denied") && !contents.contains("private"));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires script/test-database-routes.mjs --cluster-only"]
    async fn live_routes_cluster_key_workbench() -> Result<()> {
        ensure!(env::var("LUMA_DATABASE_TEST_ROUTING")? == "isolated");
        let ports = env::var("LUMA_DATABASE_TEST_CLUSTER_PORTS")?
            .split(',')
            .map(str::parse::<u16>)
            .collect::<Result<Vec<_>, _>>()?;
        let [seed, second, third] = ports.as_slice() else {
            bail!("Expected three Redis nodes")
        };
        let mut source = redis_source(*seed);
        source.route = Route::Cluster {
            peers: format!("127.0.0.1:{second},127.0.0.1:{third}"),
        };
        let mut fixture = Fixture::new(source)?;
        let key = format!("{}:{{a}}", fixture.source.id);
        let renamed = format!("{key}:renamed");
        execute(
            &fixture.source,
            &fixture.secret,
            &Operation::Query(format!("SET {key} example")),
            Risk::Write,
        )
        .await?;
        let snapshot = fixture.inspect(&key).await?;
        assert!(snapshot.plan(Change::Rename("other:{b}".into())).is_err());
        snapshot
            .plan(Change::Rename(renamed.clone()))?
            .execute(String::new(), true)
            .await?;
        fixture.apply(&renamed, replace("edited")).await?;
        assert_eq!(
            fixture.inspect(&renamed).await?.page.rows,
            vec![vec![Some("edited".to_owned())]]
        );
        fixture.source.route = Route::Cluster {
            peers: format!("127.0.0.1:{second}"),
        };
        assert!(fixture.inspect(&renamed).await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_workbench_restricted_acl_and_expired_keys() -> Result<()> {
        use sha2::{Digest as _, Sha256};

        let mut fixture = Fixture::local()?;
        let mut connection = connect(&fixture.source, &fixture.secret).await?;
        let key = fixture.source.id.to_string();
        cmd("SET")
            .arg(&key)
            .arg("original")
            .query_async::<()>(&mut connection)
            .await?;
        let pending = fixture.inspect(&key).await?.plan(replace("recreated"))?;
        cmd("PEXPIREAT")
            .arg(&key)
            .arg(1)
            .query_async::<()>(&mut connection)
            .await?;
        assert_eq!(
            pending
                .execute(String::new(), true)
                .await
                .expect_err("expired key")
                .to_string(),
            STALE
        );
        assert!(
            !cmd("EXISTS")
                .arg(&key)
                .query_async::<bool>(&mut connection)
                .await?
        );

        cmd("SET")
            .arg(&key)
            .arg("original")
            .query_async::<()>(&mut connection)
            .await?;
        fixture.source.user = format!("test-{}", fixture.source.id);
        fixture.secret = Zeroizing::new(Uuid::new_v4().to_string());
        cmd("ACL")
            .arg("SETUSER")
            .arg(&fixture.source.user)
            .arg("on")
            .arg(format!("#{:x}", Sha256::digest(fixture.secret.as_bytes())))
            .arg(format!("~{key}"))
            .arg(&[
                "+select",
                "+type",
                "+ttl",
                "+pttl",
                "+strlen",
                "+getrange",
                "+set",
            ])
            .query_async::<()>(&mut connection)
            .await?;
        let read_only = fixture.inspect(&key).await?;
        assert_eq!(read_only.read_only_reason(), Some(WATCH_DENIED));
        assert!(read_only.plan(replace("denied")).is_err());
        cmd("ACL")
            .arg("SETUSER")
            .arg(&fixture.source.user)
            .arg("+watch")
            .query_async::<()>(&mut connection)
            .await?;
        assert_eq!(
            fixture
                .apply(&key, replace("denied"))
                .await
                .expect_err("MULTI denied")
                .to_string(),
            DENIED
        );
        assert_eq!(
            cmd("GET")
                .arg(&key)
                .query_async::<String>(&mut connection)
                .await?,
            "original"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_workbench_approval_expiry_and_conflicts() -> Result<()> {
        let mut fixture = Fixture::local()?;
        let mut connection = connect(&fixture.source, &fixture.secret).await?;
        let key = fixture.source.id.to_string();
        let target = format!("{key}:target");
        cmd("SET")
            .arg(&key)
            .arg("before")
            .arg("EX")
            .arg(60)
            .query_async::<()>(&mut connection)
            .await?;
        let expiration = || {
            let mut command = cmd("PEXPIRETIME");
            command.arg(&key);
            command
        };
        let deadline = expiration().query_async::<i64>(&mut connection).await?;
        let snapshot = fixture.inspect(&key).await?;
        assert!(snapshot.ttl().is_some() && snapshot.length() == 6);
        assert!(snapshot.plan(Change::Expire(0)).is_err());
        assert!(snapshot.plan(Change::Expire(u32::MAX)).is_err());
        assert!(snapshot.plan(Change::Rename(key.clone())).is_err());
        assert!(snapshot.plan(Change::Remove(0)).is_err());
        assert!(snapshot.plan(replace("before")).is_err());
        assert!(snapshot.plan(replace("x\0")).is_err());
        assert!(snapshot.plan(replace("x\u{202e}")).is_err());
        assert!(snapshot.plan(replace(&"x".repeat(MAX_CELL + 1))).is_err());
        snapshot
            .plan(Change::Delete)?
            .execute("wrong".into(), true)
            .await
            .expect_err("deletion needs the exact name");
        snapshot
            .plan(replace("bad"))?
            .execute(String::new(), false)
            .await
            .expect_err("refused");
        let value = "line\n\"quote\" ; DEL unrelated";
        let plan = snapshot.plan(replace(value))?;
        assert!(plan.preview().contains("\\n") && !plan.preview().contains('\n'));
        plan.execute(String::new(), true).await?;
        assert_eq!(
            cmd("GET")
                .arg(&key)
                .query_async::<String>(&mut connection)
                .await?,
            value
        );
        assert_eq!(
            expiration().query_async::<i64>(&mut connection).await?,
            deadline
        );
        assert!(
            snapshot
                .plan(replace("stale"))?
                .execute(String::new(), true)
                .await
                .is_err()
        );
        let snapshot = fixture.inspect(&key).await?;
        cmd("DEL")
            .arg(&key)
            .query_async::<()>(&mut connection)
            .await?;
        cmd("SET")
            .arg(&key)
            .arg(value)
            .arg("PXAT")
            .arg(deadline)
            .query_async::<()>(&mut connection)
            .await?;
        assert_eq!(
            snapshot
                .plan(replace("stale"))?
                .execute(String::new(), true)
                .await
                .expect_err("ABA")
                .to_string(),
            STALE
        );
        let snapshot = fixture.inspect(&key).await?;
        cmd("EXPIRE")
            .arg(&key)
            .arg(120)
            .query_async::<()>(&mut connection)
            .await?;
        assert_eq!(
            snapshot
                .plan(Change::Persist)?
                .execute(String::new(), true)
                .await
                .expect_err("TTL changed")
                .to_string(),
            STALE
        );
        fixture.apply(&key, Change::Persist).await?;
        assert!(fixture.inspect(&key).await?.ttl().is_none());
        fixture.apply(&key, Change::Expire(3600)).await?;
        assert!(fixture.inspect(&key).await?.ttl().is_some());
        let renamed = format!("{target}:renamed");
        cmd("SET")
            .arg(&target)
            .arg("unrelated")
            .query_async::<()>(&mut connection)
            .await?;
        assert_eq!(
            fixture
                .apply(&key, Change::Rename(target.clone()))
                .await
                .expect_err("conflict")
                .to_string(),
            TARGET_EXISTS
        );
        assert_eq!(
            cmd("GET")
                .arg(&target)
                .query_async::<String>(&mut connection)
                .await?,
            "unrelated"
        );
        fixture.apply(&key, Change::Rename(renamed.clone())).await?;
        let snapshot = fixture.inspect(&renamed).await?;
        assert!(snapshot.ttl().is_some());
        let plan = snapshot.plan(Change::Delete)?;
        snapshot.request.session.close();
        assert!(plan.execute(renamed.clone(), true).await.is_err());
        fixture.apply(&renamed, Change::Delete).await?;
        assert!(fixture.inspect(&renamed).await.is_err());
        for bytes in [vec![255], vec![0], vec![b'c'; MAX_CELL + 1]] {
            cmd("SET")
                .arg(&key)
                .arg(bytes)
                .query_async::<()>(&mut connection)
                .await?;
            let snapshot = fixture.inspect(&key).await?;
            assert_eq!(snapshot.read_only_reason(), Some(LIMITED));
            assert!(snapshot.plan(Change::Delete).is_err());
        }
        for (production, read_only) in [(false, true), (true, false)] {
            fixture.source.production = production;
            fixture.source.read_only = read_only;
            let protected = fixture.inspect(&target).await?;
            assert_eq!(protected.read_only_reason(), Some(READ_ONLY));
            assert!(protected.plan(Change::Delete).is_err());
        }
        let log = std::fs::read_to_string(fixture.audit.path().join("audit.log"))?;
        assert!(log.contains("redis-key-declined") && log.contains("approved-dispatch"));
        assert!(!log.contains("unrelated") && !log.contains(&target));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_workbench_collections() -> Result<()> {
        let fixture = Fixture::local()?;
        let mut connection = connect(&fixture.source, &fixture.secret).await?;
        for (kind, command, args) in [
            ("hash", "HSET", "field initial"),
            ("list", "RPUSH", "initial"),
            ("set", "SADD", "initial"),
            ("zset", "ZADD", "1 initial"),
            ("stream", "XADD", "* field initial"),
        ] {
            let key = format!("{}:{kind}", fixture.source.id);
            cmd(command)
                .arg(&key)
                .arg(args.split(' ').collect::<Vec<_>>())
                .query_async::<()>(&mut connection)
                .await?;
            fixture.apply(&key, Change::Expire(600)).await?;
            if matches!(kind, "hash" | "list" | "zset") {
                fixture.apply(&key, replace("42")).await?;
                assert!(
                    fixture
                        .inspect(&key)
                        .await?
                        .page
                        .rows
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|cell| cell == "42")
                );
            }
            fixture.apply(&key, insert("new", "100")).await?;
            let snapshot = fixture.inspect(&key).await?;
            assert_eq!(snapshot.length(), 2);
            assert!(snapshot.ttl().is_some());
            if matches!(kind, "hash" | "set" | "zset") {
                assert!(snapshot.plan(insert("new", "99")).is_err());
            }
            if kind != "list" {
                let plan = snapshot.plan(Change::Remove(0))?;
                assert_eq!(plan.confirmation(), Some(key.as_str()));
                plan.execute(key.clone(), true).await?;
                assert_eq!(fixture.inspect(&key).await?.length(), 1);
            }
            if kind == "hash" {
                let field = fixture
                    .inspect(&key)
                    .await?
                    .page
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .cloned()
                    .flatten()
                    .context("hash field")?;
                cmd("HEXPIRE")
                    .arg(&key)
                    .arg(120)
                    .arg("FIELDS")
                    .arg(1)
                    .arg(&field)
                    .query_async::<()>(&mut connection)
                    .await?;
                assert_eq!(
                    fixture
                        .apply(&key, replace("replacement"))
                        .await
                        .expect_err("field TTL lost")
                        .to_string(),
                    EXPIRED_FIELD
                );
            }
        }
        Ok(())
    }
}
