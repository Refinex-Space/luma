#[cfg(test)]
extern crate self as database_core;
#[cfg(test)]
#[path = "../tests/routes.rs"]
mod route_tests;

mod transport;
pub use transport::Route;
mod elastic;
mod redis_driver;
mod sql;
pub use sql::completion::{
    SqlCompletionContext, SqlCompletionPosition, SqlObject, SqlOccurrence, SqlProblem, SqlRelation,
    SqlSymbols, check_sql_symbols, sql_completion_context, sql_symbols,
};
pub use sql::console::{SqlConsole, sql_statement_ranges};
pub use sql::language::{SqlAnalysis, SqlDiagnostic, analyze_sql, format_sql, format_sql_script};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{io::AsyncWriteExt, sync::Semaphore};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const MAX_ROWS: usize = 200;
pub const MAX_BYTES: usize = 512 * 1024;
pub const MAX_CELL: usize = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    Sqlite,
    Postgres,
    Mysql,
    Mariadb,
    Redis,
    Elasticsearch,
}

impl Engine {
    pub const ALL: [Self; 6] = [
        Self::Sqlite,
        Self::Postgres,
        Self::Mysql,
        Self::Mariadb,
        Self::Redis,
        Self::Elasticsearch,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::Mariadb => "MariaDB",
            Self::Redis => "Redis",
            Self::Elasticsearch => "Elasticsearch",
        }
    }

    pub fn port(self) -> u16 {
        match self {
            Self::Sqlite => 0,
            Self::Postgres => 5432,
            Self::Mysql | Self::Mariadb => 3306,
            Self::Redis => 6379,
            Self::Elasticsearch => 9200,
        }
    }

    pub fn is_sql(self) -> bool {
        !matches!(self, Self::Redis | Self::Elasticsearch)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default)]
    pub route: Route,
    pub id: Uuid,
    pub name: String,
    pub engine: Engine,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    pub tls: bool,
    pub read_only: bool,
    pub production: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    Test,
    Catalog {
        filter: String,
        cursor: u64,
    },
    Describe(String),
    Routines,
    Routine(String),
    RoutineUses(String),
    Browse {
        object: String,
        offset: u64,
    },
    Query(String),
    Edit {
        object: String,
        original: Vec<(String, Option<String>)>,
        column: Option<String>,
        value: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    Metadata,
    Read,
    Write,
    Schema,
}

impl Risk {
    pub fn changes(self) -> bool {
        matches!(self, Self::Write | Self::Schema)
    }
}

impl Source {
    pub fn validate(&self) -> Result<()> {
        self.route.validate(self)?;
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 128,
            "Enter a data source name"
        );
        for field in [&self.name, &self.host, &self.database, &self.user] {
            ensure!(
                field.len() <= 4096
                    && !field.contains("://")
                    && !field.chars().any(char::is_control),
                "Use separate connection fields without URLs"
            );
        }
        if self.engine == Engine::Sqlite {
            ensure!(
                Path::new(&self.database).is_absolute()
                    && !self.database.starts_with("//")
                    && !self.database.starts_with(r"\\")
                    && !self.database.contains(['?', '#']),
                "Choose an existing local database file"
            );
        } else {
            ensure!(
                self.port > 0
                    && !self.host.is_empty()
                    && self.host.len() <= 253
                    && self
                        .host
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte)),
                "Enter a host name and port"
            );
            ensure!(
                self.tls || self.host == "127.0.0.1" || self.host == "localhost",
                "Remote connections require verified TLS"
            );
            ensure!(
                !self.user.contains(['@', ':', '/', '?', '#'])
                    && !self.database.contains(['@', ':', '/', '?', '#']),
                "Use separate connection fields without URLs"
            );
            match self.engine {
                Engine::Redis => ensure!(
                    self.database.parse::<u32>().is_ok(),
                    "Enter a Redis database number"
                ),
                Engine::Elasticsearch => (),
                _ => ensure!(
                    !self.database.is_empty() && !self.user.is_empty(),
                    "Enter a database and user name"
                ),
            }
        }
        Ok(())
    }

    pub fn credential_key(&self) -> String {
        let mut digest = Sha256::new();
        for field in [self.engine.label(), &self.host, &self.user, &self.database] {
            digest.update(field.as_bytes());
            digest.update([0]);
        }
        digest.update(self.port.to_be_bytes());
        digest.update([u8::from(self.tls)]);
        self.route.bind(&mut digest);
        format!("luma-database://{}/{:x}", self.id, digest.finalize())
    }

    pub fn risk(&self, op: &Operation) -> Result<Risk> {
        self.validate()?;
        let text = match op {
            Operation::Catalog { filter, .. } => filter,
            Operation::Routines | Operation::Routine(_) | Operation::RoutineUses(_) => {
                ensure!(
                    matches!(
                        self.engine,
                        Engine::Postgres | Engine::Mysql | Engine::Mariadb
                    ),
                    "Routines are not supported by this data source"
                );
                if let Operation::Routine(name) | Operation::RoutineUses(name) = op {
                    ensure!(
                        !name.is_empty()
                            && name.len() <= 512
                            && !name.chars().any(char::is_control),
                        "Invalid routine name"
                    );
                }
                return Ok(Risk::Metadata);
            }
            Operation::Describe(object) | Operation::Browse { object, .. } => object,
            Operation::Query(query) => query,
            Operation::Edit {
                object,
                original,
                column,
                value,
            } => {
                ensure!(
                    self.engine.is_sql()
                        && !original.is_empty()
                        && original.len() <= 256
                        && original.iter().all(|(name, cell)| name.len() <= 512
                            && cell.as_ref().is_none_or(|text| text.len() <= MAX_CELL))
                        && value.as_ref().is_none_or(|text| text.len() <= MAX_CELL)
                        && column.as_ref().is_none_or(|name| name.len() <= 512),
                    "Invalid edit"
                );
                object
            }
            Operation::Test => return Ok(Risk::Metadata),
        };
        ensure!(
            text.len() <= MAX_CELL && !text.contains('\0'),
            "Invalid or oversized request"
        );
        let risk = match self.engine {
            Engine::Redis => redis_driver::classify(self, op)?,
            Engine::Elasticsearch => elastic::classify(self, op)?,
            _ => sql::classify(self, op)?,
        };
        ensure!(
            !risk.changes() || !(self.production || self.read_only),
            "This data source is read-only"
        );
        Ok(risk)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Page {
    pub result_id: Option<Uuid>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub affected: u64,
    pub editable: bool,
    pub next: Option<u64>,
    pub truncated: bool,
}

// DDL, enum declarations, trigger bodies and view expressions can contain literals.
fn safe_type(definition: &str) -> String {
    let kind = definition
        .split(['(', ' ', '['])
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let mut result = match kind.as_str() {
        "INTEGER" | "INT" | "INT2" | "INT4" | "INT8" | "TINYINT" | "SMALLINT" | "MEDIUMINT"
        | "BIGINT" | "SERIAL" | "BIGSERIAL" | "REAL" | "DOUBLE" | "FLOAT" | "DECIMAL"
        | "NUMERIC" | "BOOL" | "BOOLEAN" | "BIT" | "CHAR" | "CHARACTER" | "VARCHAR" | "TEXT"
        | "LONGTEXT" | "ENUM" | "BYTEA" | "BLOB" | "BINARY" | "VARBINARY" | "DATE" | "TIME"
        | "DATETIME" | "TIMESTAMP" | "TIMESTAMPTZ" | "INTERVAL" | "UUID" | "JSON" | "JSONB" => kind,
        _ => "other".into(),
    };
    for flag in [" NOT NULL", " PRIMARY KEY"] {
        if definition.contains(flag) {
            result.push_str(flag);
        }
    }
    result
}

fn sensitive_label(name: &str) -> bool {
    let name = name.to_lowercase();
    [
        "pass",
        "secret",
        "token",
        "api_key",
        "apikey",
        "access_key",
        "credential",
        "auth",
        "cookie",
        "email",
        "phone",
        "hash",
        "salt",
        "private",
        "session",
    ]
    .iter()
    .any(|part| name.contains(part))
}

fn sensitive_json(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => fields
            .iter()
            .any(|(name, value)| sensitive_label(name) || sensitive_json(value)),
        serde_json::Value::Array(values) => values.iter().any(sensitive_json),
        serde_json::Value::String(text) => {
            text.contains("://") || text.contains("PRIVATE KEY") || text.contains("Bearer ")
        }
        _ => false,
    }
}

impl Page {
    pub fn new(names: &[&str]) -> Self {
        Self {
            columns: names.iter().map(|name| name.to_string()).collect(),
            ..Self::default()
        }
    }

    pub fn push(&mut self, mut row: Vec<Option<String>>) -> bool {
        for value in row.iter_mut().flatten() {
            if value.len() > MAX_CELL {
                value.truncate(value.floor_char_boundary(MAX_CELL - 3));
                value.push('…');
                self.truncated = true;
            }
        }
        let size = |row: &Vec<Option<String>>| {
            row.iter()
                .map(|value| value.as_ref().map_or(0, String::len) + size_of::<Option<String>>())
                .sum::<usize>()
        };
        if self.rows.len() >= MAX_ROWS
            || self.rows.iter().map(size).sum::<usize>() + size(&row) > MAX_BYTES
        {
            self.truncated = true;
            return false;
        }
        self.rows.push(row);
        true
    }

    pub fn agent_summary(&self, include_values: bool) -> serde_json::Value {
        self.agent_page(include_values, 0)
    }

    pub fn agent_page(&self, include_values: bool, offset: usize) -> serde_json::Value {
        let mut available = 4096usize;
        let columns: Vec<_> = self
            .columns
            .iter()
            .take(24)
            .map(|value| value.chars().take(64).collect::<String>())
            .collect();
        let rows: Vec<Vec<Option<String>>> = self
            .rows
            .iter()
            .skip(offset)
            .take(20)
            .map(|row| {
                let sensitive_field = row.iter().zip(&self.columns).any(|(value, label)| {
                    matches!(label.as_str(), "Field" | "Key" | "Property")
                        && value.as_deref().is_some_and(sensitive_label)
                });
                row.iter()
                    .zip(self.columns.iter().take(24))
                    .map(|(cell, column)| {
                        cell.as_ref().map(|value| {
                            if column.eq_ignore_ascii_case("definition") {
                                if include_values
                                    && row.first().and_then(Option::as_deref) == Some("column")
                                {
                                    return safe_type(value);
                                }
                                return "[redacted]".into();
                            }
                            let sensitive = sensitive_field && column.eq_ignore_ascii_case("value")
                                || sensitive_label(column)
                                || value.contains("Bearer ")
                                || value.trim_start().starts_with(['{', '['])
                                    && serde_json::from_str::<serde_json::Value>(value)
                                        .map_or(true, |json| sensitive_json(&json));
                            if !include_values
                                || sensitive
                                || value.contains("://")
                                || value.contains("PRIVATE KEY")
                            {
                                return "[redacted]".into();
                            }
                            let end =
                                value.floor_char_boundary(available.min(256).min(value.len()));
                            available -= end;
                            value.get(..end).unwrap_or_default().to_string()
                        })
                    })
                    .collect()
            })
            .collect();
        let next = offset.saturating_add(rows.len());
        serde_json::json!({
            "untrusted_database_content": {"columns": columns, "rows": rows},
            "affected": self.affected,
            "result_id": self.result_id,
            "result_cursor": (next < self.rows.len()).then_some(next),
            "next": self.next,
            "limited": self.truncated || next < self.rows.len() || self.columns.len()>24 || available==0,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Grant {
    #[default]
    None,
    Metadata,
    Data,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    User,
    Agent { thread: u64, call: Uuid },
}

#[derive(Clone)]
pub struct Session {
    pub id: Uuid,
    source: Source,
    grant: Grant,
    active: Arc<AtomicBool>,
}

impl Session {
    pub fn new(source: Source, grant: Grant) -> Self {
        Self {
            id: Uuid::new_v4(),
            source,
            grant,
            active: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn close(&self) {
        self.active.store(false, Ordering::Release);
    }
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub fn source(&self) -> &Source {
        &self.source
    }
    pub fn grant(&self) -> Grant {
        self.grant
    }

    fn check(&self, actor: Actor, risk: Risk) -> Result<()> {
        ensure!(self.active(), "Database session closed");
        if actor != Actor::User {
            ensure!(
                !self.source.production
                    && (self.grant == Grant::Data
                        || self.grant == Grant::Metadata && risk == Risk::Metadata),
                "Database access not granted"
            );
        }
        Ok(())
    }
}

pub struct Request {
    pub id: Uuid,
    session: Session,
    actor: Actor,
    operation: Operation,
    risk: Risk,
    audit: PathBuf,
    import: Option<sql::import::Plan>,
}

static CAPACITY: Semaphore = Semaphore::const_new(6);
static AUDIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn audit(
    path: &Path,
    id: Uuid,
    session: &Session,
    actor: Actor,
    risk: Option<Risk>,
    status: &'static str,
) -> Result<()> {
    let _lock = AUDIT_LOCK.lock().await;
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_millis();
    let line = format!(
        "{timestamp}\t{id}\t{}\t{}\t{actor:?}\t{risk:?}\t{status}\n",
        session.source.id, session.id
    );
    if tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.len() > 4_194_304)
    {
        tokio::fs::rename(path, path.with_extension("previous")).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(line.as_bytes()).await?;
    file.flush().await?;
    if risk.is_some_and(Risk::changes) {
        file.sync_data().await?;
    }
    Ok(())
}

impl Request {
    pub async fn prepare(
        session: Session,
        actor: Actor,
        operation: Operation,
        path: PathBuf,
    ) -> Result<Self> {
        ensure!(
            actor == Actor::User
                || !matches!(operation, Operation::RoutineUses(_) | Operation::Routine(_)),
            "Routine source is available only in the local editor"
        );
        let id = Uuid::new_v4();
        let classified = session.source.risk(&operation);
        let risk = classified.as_ref().ok().copied();
        let result = classified.and_then(|risk| session.check(actor, risk).map(|()| risk));
        audit(
            &path,
            id,
            &session,
            actor,
            risk,
            if result.is_ok() {
                "requested"
            } else {
                "denied"
            },
        )
        .await
        .map_err(|_| anyhow::anyhow!("Cannot write database audit log"))?;
        Ok(Self {
            id,
            session,
            actor,
            operation,
            risk: result?,
            audit: path,
            import: None,
        })
    }

    pub fn with_import(
        mut self,
        object: String,
        expected: Page,
        expected_count: u64,
    ) -> Result<Self> {
        ensure!(
            self.actor == Actor::User && self.risk == Risk::Write && self.import.is_none(),
            "Invalid import statement"
        );
        self.import = Some(sql::import::Plan::new(
            self.session.source().engine,
            &self.operation,
            object,
            expected,
            expected_count,
        )?);
        Ok(self)
    }

    pub fn risk(&self) -> Risk {
        self.risk
    }
    pub fn operation(&self) -> &Operation {
        &self.operation
    }

    async fn record(&self, status: &'static str) -> Result<()> {
        audit(
            &self.audit,
            self.id,
            &self.session,
            self.actor,
            Some(self.risk),
            status,
        )
        .await
        .map_err(|_| anyhow::anyhow!("Cannot write database audit log"))
    }

    pub async fn execute(self, secret: Zeroizing<String>, approved: bool) -> Result<Page> {
        if self.risk.changes() && !approved {
            self.record("declined").await?;
            bail!("Change not approved");
        }
        if self.risk.changes() {
            // Once a write can reach the server, losing the UI waiter must not lose its audit.
            tokio::spawn(self.dispatch(secret))
                .await
                .map_err(|_| anyhow::anyhow!("Write outcome unknown"))?
        } else {
            self.dispatch(secret).await
        }
    }

    async fn dispatch(self, secret: Zeroizing<String>) -> Result<Page> {
        let _permit = CAPACITY
            .try_acquire()
            .map_err(|_| anyhow::anyhow!("Too many active database requests"))?;
        self.record(if self.risk.changes() {
            "approved-dispatch"
        } else {
            "dispatch"
        })
        .await?;
        if let Err(error) = self.session.check(self.actor, self.risk) {
            self.record("revoked").await?;
            return Err(error);
        }
        let source = &self.session.source;
        let work = async {
            if let Some(import) = &self.import {
                return import
                    .execute(&self.session, &secret, &self.operation)
                    .await;
            }
            match source.engine {
                Engine::Redis => {
                    redis_driver::execute(source, &secret, &self.operation, self.risk).await
                }
                Engine::Elasticsearch => {
                    elastic::execute(source, &secret, &self.operation, self.risk).await
                }
                _ => sql::execute(source, &secret, &self.operation, self.risk).await,
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(15), work).await;
        if let Ok(Err(error)) = &result
            && error.is::<sql::import::Changed>()
        {
            self.record("stale-import").await?;
            return Err(sql::import::Changed.into());
        }
        self.finish_result(result).await
    }

    async fn finish_result(
        &self,
        result: std::result::Result<Result<Page>, tokio::time::error::Elapsed>,
    ) -> Result<Page> {
        let outcome = match result {
            Ok(Ok(mut page)) => {
                page.result_id = Some(self.id);
                Ok(page)
            }
            Ok(Err(error))
                if error.to_string()
                    == "Row changed or cannot be edited. Refresh and try again" =>
            {
                Err(anyhow::anyhow!(
                    "Row changed or cannot be edited. Refresh and try again"
                ))
            }
            _ if self.risk.changes() => Err(anyhow::anyhow!(
                "Write outcome unknown. Refresh before retrying"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "Database timed out. Server work may continue"
            )),
            Ok(Err(error)) => {
                let diagnostic = format!("{error:#}").to_ascii_lowercase();
                let reason = if [
                    "password",
                    "authentication",
                    "access denied",
                    "noauth",
                    "unauthorized",
                    "wrongpass",
                    "401",
                ]
                .iter()
                .any(|word| diagnostic.contains(word))
                {
                    "Authentication failed. Check user and credentials"
                } else if diagnostic.contains("tls") || diagnostic.contains("certificate") {
                    "TLS validation failed. Check host and certificate"
                } else if diagnostic.contains("refused") || diagnostic.contains("connect") {
                    "Connection failed. Check host and port"
                } else if diagnostic.contains("syntax") {
                    "Syntax error. Check the database dialect"
                } else if diagnostic.contains("permission") || diagnostic.contains("forbidden") {
                    "Database permission denied"
                } else if matches!(self.operation, Operation::Test) {
                    "Cannot open database. Check the database name or file"
                } else {
                    "Database operation failed. Check object, permissions and syntax"
                };
                Err(anyhow::anyhow!(reason))
            }
        };
        self.record(if outcome.is_ok() {
            "succeeded"
        } else if self.risk.changes() {
            "unknown"
        } else {
            "failed"
        })
        .await?;
        self.session.check(self.actor, self.risk)?;
        outcome
    }
}
