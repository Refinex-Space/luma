#[cfg(test)]
extern crate self as database_core;
#[cfg(test)]
#[path = "../tests/routes.rs"]
mod route_tests;

mod transport;
pub use transport::Route;
mod elastic;
mod orm_catalog;
mod redis_driver;
mod sql;
pub use elastic::discover as elastic_discover;
pub use orm_catalog::{MappingStatus, MappingTarget, ResolvedMapping};
pub use redis_driver::key as redis_key;
pub use sql::admin;
pub use sql::completion::{
    SqlCompletionContext, SqlCompletionPosition, SqlObject, SqlOccurrence, SqlProblem, SqlRelation,
    SqlSymbols, check_sql_symbols, sql_completion_context, sql_symbols,
};
pub use sql::console::{SqlConsole, sql_statement_ranges};
pub use sql::dump;
pub use sql::edit::{EditBatch, EditChange, EditRollback, EditSchema, EditStatement};
pub use sql::language::{SqlAnalysis, SqlDiagnostic, analyze_sql, format_sql, format_sql_script};
pub use sql::routine::{RoutineCall, RoutineSignature};
pub use sql::schema_change::{ConstraintKind, Plan as TablePlan, ReferenceAction, TableEdit};
pub use sql::search::SearchKind;
pub use sql::table_view::{FilterOperator, TableFilter, TableSort, TableView};

use anyhow::{Context as _, Result, bail, ensure};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TlsMode {
    Disabled,
    VerifyIdentity,
    Preferred,
    Required,
    VerifyCa,
}

impl From<bool> for TlsMode {
    fn from(verified: bool) -> Self {
        if verified {
            Self::VerifyIdentity
        } else {
            Self::Disabled
        }
    }
}

fn deserialize_tls<'de, D: serde::Deserializer<'de>>(input: D) -> Result<TlsMode, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Legacy(bool),
        Mode(TlsMode),
    }
    Ok(match Stored::deserialize(input)? {
        Stored::Legacy(verified) => verified.into(),
        Stored::Mode(mode) => mode,
    })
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
    #[serde(deserialize_with = "deserialize_tls")]
    pub tls: TlsMode,
    #[serde(default)]
    pub ca_cert: String,
    pub read_only: bool,
    pub production: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    TableDesign(Box<TablePlan>),
    Test,
    Catalog {
        filter: String,
        cursor: u64,
    },
    Search {
        filter: String,
        cursor: u64,
        regex: bool,
    },
    SearchObjects {
        filter: String,
        cursor: u64,
        kind: SearchKind,
        /// The schema on PostgreSQL, or the catalog on MySQL and MariaDB.
        database: Option<String>,
    },
    Describe(String),
    Routines,
    Routine(String),
    RoutineUses(String),
    RoutineSignature {
        name: String,
        kind: String,
    },
    CallRoutine(RoutineCall),
    Browse {
        object: String,
        offset: u64,
    },
    Query(String),
    EditBatch(Box<EditBatch>),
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
    pub fn requires_transport_confirmation(&self) -> bool {
        self.engine != Engine::Sqlite
            && self.tls != TlsMode::VerifyIdentity
            && !matches!(self.route, Route::Ssh { .. })
            && (!matches!(self.host.as_str(), "localhost" | "127.0.0.1")
                || matches!(&self.route, Route::Cluster { peers } if peers.split(',').any(|node| {
                    node.trim().rsplit_once(':').is_some_and(|(host, _)| !matches!(host, "localhost" | "127.0.0.1"))
                })))
    }

    pub fn lists_databases(&self) -> bool {
        matches!(self.engine, Engine::Mysql | Engine::Mariadb) && self.database.is_empty()
    }

    async fn ca_pem(&self) -> Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt as _;
        if self.ca_cert.is_empty() {
            return Ok(None);
        }
        let error = "Cannot read CA certificate";
        let metadata = tokio::fs::metadata(&self.ca_cert).await.context(error)?;
        let limit = 1024 * 1024;
        ensure!(metadata.is_file() && metadata.len() <= limit, error);
        let mut pem = Vec::new();
        tokio::fs::File::open(&self.ca_cert)
            .await
            .context(error)?
            .take(limit + 1)
            .read_to_end(&mut pem)
            .await
            .context(error)?;
        ensure!(
            pem.len() <= limit as usize
                && reqwest::Certificate::from_pem_bundle(&pem).is_ok_and(|certs| !certs.is_empty()),
            "Invalid CA certificate"
        );
        Ok(Some(pem))
    }

    pub fn validate(&self) -> Result<()> {
        self.route.validate(self)?;
        ensure!(
            matches!(self.tls, TlsMode::Disabled | TlsMode::VerifyIdentity)
                || matches!(
                    self.engine,
                    Engine::Mysql | Engine::Mariadb | Engine::Postgres
                ),
            "Unsupported TLS mode"
        );
        ensure!(
            self.ca_cert.is_empty()
                || (matches!(self.tls, TlsMode::VerifyIdentity | TlsMode::VerifyCa)
                    && Path::new(&self.ca_cert).is_absolute()
                    && !self.ca_cert.starts_with("//")
                    && !self.ca_cert.starts_with(r"\\")
                    && self.ca_cert.len() <= 4096
                    && !self.ca_cert.chars().any(char::is_control)),
            "Choose a local CA certificate file"
        );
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
                self.engine != Engine::Elasticsearch || !self.requires_transport_confirmation(),
                "Remote connections require verified TLS"
            );
            ensure!(
                !self.user.contains(['@', ':', '/', '?', '#'])
                    && !self.database.contains(['@', ':', '/', '?', '#']),
                "Use separate connection fields without URLs"
            );
            match self.engine {
                Engine::Redis => ensure!(
                    self.database.is_empty() || self.database.parse::<u32>().is_ok(),
                    "Enter a Redis database number"
                ),
                Engine::Elasticsearch => (),
                _ => ensure!(!self.user.trim().is_empty(), "Enter a user name"),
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
        // Existing keychain entries used a single 0/1 byte for TLS.
        digest.update([match self.tls {
            TlsMode::Disabled => 0,
            TlsMode::VerifyIdentity => 1,
            TlsMode::Preferred => 2,
            TlsMode::Required => 3,
            TlsMode::VerifyCa => 4,
        }]);
        if !self.ca_cert.is_empty() {
            digest.update(b"ca\0");
            digest.update(self.ca_cert.as_bytes());
            digest.update([0]);
        }
        self.route.bind(&mut digest);
        format!("luma-database://{}/{:x}", self.id, digest.finalize())
    }

    pub fn risk(&self, op: &Operation) -> Result<Risk> {
        self.validate()?;
        ensure!(
            !self.lists_databases()
                || matches!(
                    op,
                    Operation::Test
                        | Operation::Catalog { .. }
                        | Operation::Search { .. }
                        | Operation::SearchObjects { .. }
                ),
            "Select a database first"
        );
        let text = match op {
            Operation::TableDesign(plan) => plan.table(),
            Operation::Catalog { filter, .. } => filter,
            Operation::Search { filter, .. } | Operation::SearchObjects { filter, .. } => {
                ensure!(
                    !filter.is_empty() && filter.len() <= 256 && !filter.contains(char::is_control),
                    "Enter a search pattern up to 256 bytes"
                );
                ensure!(
                    !matches!(op, Operation::Search { regex: true, .. })
                        || self.engine == Engine::Redis,
                    "Regular expressions require Redis"
                );
                if let Operation::SearchObjects { database, .. } = op {
                    ensure!(
                        self.engine.is_sql()
                            && database.as_deref().is_none_or(|database| {
                                matches!(
                                    self.engine,
                                    Engine::Mysql | Engine::Mariadb | Engine::Postgres
                                ) && !database.is_empty()
                                    && database.len() <= 256
                                    && !database.contains(char::is_control)
                            }),
                        "Invalid database object name"
                    );
                }
                filter
            }
            Operation::RoutineSignature { name, .. } => name,
            Operation::CallRoutine(call) => call.name(),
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
            Operation::EditBatch(batch) => {
                ensure!(self.engine.is_sql(), "Invalid edit");
                batch.object()
            }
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
    #[serde(skip)]
    pub numeric_cells: Vec<Vec<bool>>,
    #[serde(skip)]
    pub binary_cells: Vec<Vec<bool>>,
    #[serde(skip)]
    pub routine: Option<Arc<RoutineSignature>>,
    #[serde(skip)]
    pub routine_signatures: Vec<Arc<RoutineSignature>>,
    #[serde(skip)]
    pub routine_output: Option<Box<Page>>,
    #[serde(skip)]
    pub redis_type: Option<String>,
    #[serde(skip)]
    pub elastic: Option<elastic_discover::Summary>,
    #[serde(skip)]
    pub table_view: Option<TableView>,
    #[doc(hidden)]
    #[serde(skip)]
    pub table_origin: Option<sql::table_view::Origin>,
    pub affected: u64,
    pub editable: bool,
    #[serde(skip)]
    pub edit_schema: Option<Arc<EditSchema>>,
    #[serde(skip)]
    pub edit_blocked: Option<&'static str>,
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

    /// Decide sensitivity before projecting a selection that may omit the field name.
    pub fn sensitive_field(&self, row: &[Option<String>]) -> bool {
        row.iter().zip(&self.columns).any(|(value, label)| {
            matches!(label.as_str(), "Field" | "Key" | "Property")
                && value.as_deref().is_some_and(sensitive_label)
        })
    }

    pub fn agent_summary(&self, include_values: bool) -> serde_json::Value {
        self.agent_page(include_values, 0)
    }

    pub fn agent_page(&self, include_values: bool, offset: usize) -> serde_json::Value {
        if self.routine.is_some()
            || !self.routine_signatures.is_empty()
            || self.routine_output.is_some()
        {
            return serde_json::Value::Null;
        }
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
                let sensitive_field = self.sensitive_field(row);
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
    configured: Option<Arc<Source>>,
    grant: Grant,
    active: Arc<AtomicBool>,
    parent: Option<Arc<Session>>,
    sqlite_file: Option<sql::SqliteFile>,
    call_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Session {
    pub fn new(source: Source, grant: Grant) -> Self {
        Self {
            id: Uuid::new_v4(),
            sqlite_file: sql::SqliteFile::capture(&source),
            source,
            configured: None,
            grant,
            active: Arc::new(AtomicBool::new(true)),
            parent: None,
            call_live: None,
        }
    }

    pub fn close(&self) {
        self.active.store(false, Ordering::Release);
    }
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
            && self.parent.as_ref().is_none_or(|parent| parent.active())
            && self.call_live.as_ref().is_none_or(|live| live())
    }

    pub fn target_is_current(&self) -> bool {
        if !self.active() {
            return false;
        }
        if self.source.engine == Engine::Sqlite
            && (self.sqlite_file.is_none()
                || self.sqlite_file != sql::SqliteFile::capture(&self.source))
        {
            // An old approval must not become usable again if the original file reappears.
            self.close();
            return false;
        }
        true
    }

    pub fn share(&self, grant: Grant) -> Result<Self> {
        ensure!(
            self.grant == Grant::None
                && grant != Grant::None
                && !self.source.production
                && !self.source.lists_databases()
                && self.target_is_current(),
            "Database access not granted"
        );
        Ok(Self {
            parent: Some(Arc::new(self.clone())),
            ..self.renew(grant)
        })
    }

    pub fn for_call(&self, live: Arc<dyn Fn() -> bool + Send + Sync>) -> Result<Self> {
        ensure!(
            self.grant != Grant::None
                && self.call_live.is_none()
                && self.target_is_current()
                && live(),
            "Database access not granted"
        );
        Ok(Self {
            call_live: Some(live),
            ..self.clone()
        })
    }
    pub fn source(&self) -> &Source {
        &self.source
    }
    pub fn configured_source(&self) -> &Source {
        self.configured.as_deref().unwrap_or(&self.source)
    }

    pub fn select_database(&self, database: String) -> Result<Self> {
        ensure!(
            self.active() && matches!(self.source.engine, Engine::Mysql | Engine::Mariadb),
            "Cannot switch databases"
        );
        let mut source = self.source.clone();
        source.database = database;
        source.validate()?;
        let mut next = Self::new(source, Grant::None);
        // Only the catalog can change. The keychain entry stays bound to the saved endpoint.
        next.configured = Some(Arc::new(self.configured_source().clone()));
        Ok(next)
    }

    pub fn database_probe(&self, database: String) -> Result<Self> {
        let mut probe = self.select_database(database)?;
        probe.parent = Some(Arc::new(self.clone()));
        Ok(probe)
    }

    pub fn renew(&self, grant: Grant) -> Self {
        Self {
            id: Uuid::new_v4(),
            active: Arc::new(AtomicBool::new(true)),
            grant,
            ..self.clone()
        }
    }
    pub fn grant(&self) -> Grant {
        self.grant
    }

    fn check(&self, actor: Actor, risk: Risk) -> Result<()> {
        ensure!(self.active(), "Database session closed");
        if actor == Actor::User {
            ensure!(self.target_is_current(), "Database session closed");
        } else {
            ensure!(
                self.target_is_current()
                    && !self.source.production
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
    pub(crate) transaction: Option<Uuid>,
    session: Session,
    actor: Actor,
    operation: Operation,
    risk: Risk,
    audit: PathBuf,
    import: Option<sql::import::Plan>,
    schema_change: Option<sql::schema_change::Plan>,
    count_origin: Option<Box<sql::table_view::Origin>>,
}

static CAPACITY: Semaphore = Semaphore::const_new(6);
static AUDIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn audit(
    path: &Path,
    id: Uuid,
    session: &Session,
    actor: Actor,
    risk: Option<Risk>,
    status: &str,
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
        let id = match &operation {
            Operation::EditBatch(batch) => batch.id(),
            _ => Uuid::new_v4(),
        };
        let classified = session.source.risk(&operation);
        let risk = classified.as_ref().ok().copied();
        let result = classified.and_then(|risk| {
            session.check(actor, risk)?;
            if let Operation::EditBatch(batch) = &operation {
                ensure!(actor == Actor::User, "Invalid edit");
                batch.check_session(&session)?;
            }
            if let Operation::TableDesign(plan) = &operation {
                ensure!(actor == Actor::User, "Invalid schema change");
                plan.check_session(&session)?;
            }
            ensure!(
                actor == Actor::User
                    || !matches!(
                        operation,
                        Operation::Search { .. } | Operation::SearchObjects { .. }
                    ),
                "Object search is only available in the Database panel"
            );
            ensure!(
                actor == Actor::User
                    || !matches!(
                        operation,
                        Operation::RoutineUses(_)
                            | Operation::Routine(_)
                            | Operation::RoutineSignature { .. }
                            | Operation::CallRoutine(_)
                    ),
                "Routine source and calls are available only in the local editor"
            );
            if let Operation::CallRoutine(call) = &operation {
                call.check_session(&session)?;
            }
            Ok(risk)
        });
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
            transaction: None,
            session,
            actor,
            operation,
            risk: result?,
            audit: path,
            import: None,
            schema_change: None,
            count_origin: None,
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

    pub fn with_schema_change(mut self, table: String, expected: Page) -> Result<Self> {
        ensure!(
            self.actor == Actor::User && self.risk == Risk::Schema && self.schema_change.is_none(),
            "Invalid schema change"
        );
        self.schema_change = Some(sql::schema_change::Plan::new(
            self.session.source().engine,
            &self.operation,
            table,
            expected,
        )?);
        Ok(self)
    }

    pub fn risk(&self) -> Risk {
        self.risk
    }
    pub fn operation(&self) -> &Operation {
        &self.operation
    }

    async fn record(&self, status: &str) -> Result<()> {
        let tagged;
        let status = if let Some(transaction) = self.transaction {
            tagged = format!("{status}\ttransaction={transaction}");
            &tagged
        } else {
            status
        };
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

    pub async fn browse_table(self, secret: Zeroizing<String>, options: TableView) -> Result<Page> {
        if self.actor != Actor::User
            || self.risk != Risk::Read
            || !self.session.source().engine.is_sql()
            || !matches!(self.operation, Operation::Browse { .. })
        {
            self.record("browse-denied").await?;
            bail!("Invalid table view");
        }
        if let Operation::Browse { offset, .. } = &self.operation
            && let Err(error) = options.validate(*offset)
        {
            self.record("browse-denied").await?;
            return Err(error);
        }
        Box::pin(self.dispatch(secret, Some(options))).await
    }

    pub async fn execute(self, secret: Zeroizing<String>, approved: bool) -> Result<Page> {
        if self.actor == Actor::User
            && self.session.source().engine.is_sql()
            && matches!(self.operation, Operation::Browse { .. })
        {
            return self.browse_table(secret, TableView::default()).await;
        }
        if self.risk.changes() && !approved {
            self.record("declined").await?;
            bail!("Change not approved");
        }
        if self.risk.changes() {
            // Once a write can reach the server, losing the UI waiter must not lose its audit.
            tokio::spawn(self.dispatch(secret, None))
                .await
                .map_err(|_| anyhow::anyhow!("Write outcome unknown"))?
        } else {
            Box::pin(self.dispatch(secret, None)).await
        }
    }

    async fn dispatch(self, secret: Zeroizing<String>, view: Option<TableView>) -> Result<Page> {
        // A saturated pool must not turn a revoked approval into a transient busy error.
        if !self.session.active() {
            self.record("revoked").await?;
            bail!("Database session closed");
        }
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
        let shared = (self.actor != Actor::User || source.engine.is_sql()).then_some(&self.session);
        // Driver futures hold independent connection and statement buffers. Keep
        // them off the stack of nested schema changes and cross-engine requests.
        let work = Box::pin(async {
            if let Some(view) = &view {
                return sql::execute_with_view(
                    source,
                    &secret,
                    &self.operation,
                    self.risk,
                    Some((&self, view)),
                    shared,
                )
                .await;
            }
            if let Some(import) = &self.import {
                return import
                    .execute(&self.session, &secret, &self.operation)
                    .await;
            }
            if let Operation::TableDesign(plan) = &self.operation {
                return plan.execute(&self.session, &secret, &self.operation).await;
            }
            if let Some(plan) = &self.schema_change {
                return plan.execute(&self.session, &secret, &self.operation).await;
            }
            if matches!(
                self.operation,
                Operation::RoutineSignature { .. } | Operation::CallRoutine(_)
            ) {
                return sql::routine::execute(&self.session, &secret, &self.operation).await;
            }
            match source.engine {
                Engine::Redis => {
                    redis_driver::execute_checked(
                        source,
                        &secret,
                        &self.operation,
                        self.risk,
                        shared,
                    )
                    .await
                }
                Engine::Elasticsearch => {
                    elastic::execute_checked(source, &secret, &self.operation, self.risk, shared)
                        .await
                }
                _ => {
                    sql::execute_with_view(
                        source,
                        &secret,
                        &self.operation,
                        self.risk,
                        None,
                        shared,
                    )
                    .await
                }
            }
        });
        let result = tokio::time::timeout(Duration::from_secs(15), work).await;
        if view.is_some()
            && let Ok(Err(error)) = &result
            && let Some(reason) = error.downcast_ref::<sql::export::Rejected>()
        {
            self.record("browse-denied").await?;
            return Err(anyhow::anyhow!(reason.to_string()));
        }
        if let Ok(Err(error)) = &result
            && let Some(reason) = error.downcast_ref::<sql::routine::Rejected>()
        {
            self.record("routine-rejected").await?;
            return Err(anyhow::anyhow!(reason.to_string()));
        }
        if let Ok(Err(error)) = &result
            && error.is::<sql::import::Changed>()
        {
            self.record("stale-import").await?;
            return Err(sql::import::Changed.into());
        }
        if let Ok(Err(error)) = &result
            && error.is::<sql::schema_change::Changed>()
        {
            self.record("stale-schema").await?;
            return Err(sql::schema_change::Changed.into());
        }
        if let Ok(Err(error)) = &result
            && let Some(reason) = error.downcast_ref::<sql::schema_change::Rejected>()
        {
            self.record("schema-rejected").await?;
            return Err(anyhow::anyhow!(reason.to_string()));
        }
        self.finish_result(result).await
    }

    async fn finish_result(
        &self,
        result: std::result::Result<Result<Page>, tokio::time::error::Elapsed>,
    ) -> Result<Page> {
        let unsent = matches!(&self.operation, Operation::EditBatch(batch) if !batch.dispatched());
        let outcome = match result {
            Ok(Ok(mut page)) => {
                page.result_id = Some(self.id);
                Ok(page)
            }
            Ok(Err(error)) if error.is::<EditRollback>() => Err(error),
            _ if unsent => Err(anyhow::anyhow!(
                "No grid changes were sent. Check the connection and try again."
            )),
            _ if self.risk.changes() => Err(anyhow::anyhow!(
                "Write outcome unknown. Refresh before retrying"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "Database timed out. Server work may continue"
            )),
            Ok(Err(error)) => {
                let diagnostic = format!("{error:#}").to_ascii_lowercase();
                let source = self.session.source();
                let testing = matches!(self.operation, Operation::Test);
                let reason = if diagnostic.contains("ca certificate") {
                    "Cannot load CA certificate. Check the PEM file"
                } else if diagnostic.contains("does not support tls")
                    || diagnostic.contains("does not support ssl")
                    || diagnostic.contains("require_secure_transport")
                    || diagnostic.contains("insecure transport")
                {
                    "TLS mode is incompatible with the server"
                } else if diagnostic.contains("tls")
                    || diagnostic.contains("certificate")
                    || diagnostic.contains("invalid peer")
                    || diagnostic.contains("invalidcontenttype")
                {
                    "TLS validation failed. Check host and certificate"
                } else if source.engine == Engine::Redis
                    && (diagnostic.contains("db index")
                        || diagnostic.contains("refused to switch database")
                        || diagnostic.contains("select failed")
                        || diagnostic.contains("invalid db"))
                {
                    "Redis rejected the database number"
                } else if diagnostic.contains("unknown database")
                    || diagnostic.contains("3d000")
                    || diagnostic.contains("database")
                        && diagnostic.contains("does not exist")
                        && testing
                {
                    "Database not found. Check the default database"
                } else if diagnostic.contains("noperm")
                    || diagnostic.contains("denied for user") && diagnostic.contains("to database")
                {
                    "Database permission denied"
                } else if [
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
                } else if diagnostic.contains("ssh")
                    || testing && matches!(source.route, Route::Ssh { .. })
                {
                    "Check OpenSSH, the trusted host key, SSH agent and database port"
                } else if diagnostic.contains("refused") || diagnostic.contains("connect") {
                    "Connection failed. Check host and port"
                } else if diagnostic.contains("syntax") {
                    "Syntax error. Check the database dialect"
                } else if diagnostic.contains("permission") || diagnostic.contains("forbidden") {
                    "Database permission denied"
                } else if testing {
                    match source.engine {
                        Engine::Redis => {
                            "Redis connection failed. Check the port, TLS mode and authentication"
                        }
                        Engine::Sqlite => "Cannot open database. Check the database name or file",
                        _ => "Connection failed. Check host, port and TLS mode",
                    }
                } else {
                    "Database operation failed. Check object, permissions and syntax"
                };
                Err(anyhow::anyhow!(reason))
            }
        };
        self.record(if outcome.is_ok() {
            "succeeded"
        } else if outcome
            .as_ref()
            .is_err_and(|error| error.is::<EditRollback>())
        {
            "rolled-back"
        } else if unsent {
            "not-sent"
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
