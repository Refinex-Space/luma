mod script;
#[cfg(test)]
mod tests;

pub use script::{Script, StatementError};

use super::{export::Rejected, open_mysql, quote};
use crate::{Actor, CAPACITY, Engine, MAX_CELL, Risk, Session, Source};
use anyhow::{Result, anyhow, bail, ensure};
use futures::TryStreamExt as _;
use sha2::{Digest, Sha256};
use sqlx::{Executor as _, MySqlConnection, Row as _, ValueRef as _};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::io::{AsyncWriteExt as _, BufWriter};
use uuid::Uuid;
use zeroize::Zeroizing;

const DEADLINE: Duration = Duration::from_secs(900);
const INVALID: &str = "Unsupported table definition or column type. No SQL file was created.";
const TOO_LARGE: &str = "A SQL statement exceeds 16 KiB. No SQL file was created.";
const DESTINATION: &str = "Choose a new file. Existing files cannot be replaced.";
const FAILED: &str =
    "Could not write the SQL file. Check the connection, permissions and disk space.";
const DEPENDENCIES: &str =
    "Foreign keys require other tables or form a cycle. No SQL file was created.";

#[derive(Default)]
pub struct Progress {
    cancelled: AtomicBool,
    completed: AtomicUsize,
}

impl Progress {
    pub fn completed(&self) -> usize {
        self.completed.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn check(&self, session: &Session) -> Result<()> {
        ensure!(session.active(), Rejected("Database session closed"));
        ensure!(!self.cancelled(), Rejected("Operation cancelled"));
        Ok(())
    }
}

struct Job {
    session: Session,
    id: Uuid,
    audit: PathBuf,
}

impl Job {
    fn new(session: Session, audit: PathBuf) -> Result<Self> {
        let source = session.source();
        ensure!(
            session.grant() == crate::Grant::None,
            "Database access not granted"
        );
        source.validate()?;
        ensure!(
            matches!(source.engine, Engine::Mysql | Engine::Mariadb)
                && !source.database.is_empty()
                && !super::admin::is_system_database(&source.database),
            "Select a non-system MySQL or MariaDB database"
        );
        session.check(Actor::User, Risk::Metadata)?;
        Ok(Self {
            session,
            id: Uuid::new_v4(),
            audit,
        })
    }

    async fn record(&self, risk: Option<Risk>, status: &str) -> Result<()> {
        crate::audit(
            &self.audit,
            self.id,
            &self.session,
            Actor::User,
            risk,
            status,
        )
        .await
        .map_err(|_| anyhow!("Cannot write database audit log"))
    }

    fn target(&self, table: Option<&str>) -> String {
        let source = self.session.source();
        let mut digest = Sha256::new();
        digest.update(source.id.as_bytes());
        digest.update(source.database.as_bytes());
        if let Some(table) = table {
            digest.update([0]);
            digest.update(table.as_bytes());
        }
        format!("{:x}", digest.finalize())
    }
}

async fn verify_target(connection: &mut MySqlConnection, source: &Source) -> Result<()> {
    let row = connection.fetch_one(
        "SELECT COALESCE(DATABASE(), ''), VERSION(), @@SESSION.foreign_key_checks, @@SESSION.unique_checks"
    ).await?;
    let database: &str = row.try_get_unchecked(0)?;
    let version: &str = row.try_get_unchecked(1)?;
    ensure!(
        database == source.database
            && (source.engine == Engine::Mariadb) == version.contains("MariaDB"),
        Rejected("The connected database or engine does not match the selected target")
    );
    ensure!(
        row.try_get_unchecked::<&str, _>(2)? == "1" && row.try_get_unchecked::<&str, _>(3)? == "1",
        Rejected("The server must enforce foreign keys and unique constraints")
    );
    Ok(())
}

pub struct Receipt {
    pub tables: usize,
    pub rows: usize,
    bytes: u64,
}

impl Receipt {
    pub fn exceeds_runner_limits(&self) -> bool {
        self.bytes > script::LIMIT || self.rows.saturating_add(self.tables) > script::MAX_STATEMENTS
    }
}

pub async fn export(
    session: Session,
    table: Option<String>,
    data: bool,
    path: PathBuf,
    audit: PathBuf,
    secret: Zeroizing<String>,
    progress: Arc<Progress>,
) -> Result<Receipt> {
    let job = Job::new(session, audit)?;
    let risk = Some(if data { Risk::Read } else { Risk::Metadata });
    let _permit = CAPACITY
        .try_acquire()
        .map_err(|_| anyhow!("Too many active database requests"))?;
    let scope = if table.is_some() { "table" } else { "database" };
    let target = format!("{scope}-{:.16}", job.target(table.as_deref()));
    job.record(risk, &format!("dump-started-{target}")).await?;
    let write = async {
        progress.check(&job.session)?;
        ensure!(path.symlink_metadata().is_err(), Rejected(DESTINATION));
        let file = NamedTempFile::new_in(path.parent().ok_or(Rejected(FAILED))?)?;
        let mut writer =
            BufWriter::with_capacity(256 * 1024, tokio::fs::File::from_std(file.reopen()?));
        let source = job.session.source();
        let endpoint = crate::transport::open(source).await?;
        let mut connection = open_mysql(&endpoint, &secret).await?;
        progress.check(&job.session)?;
        verify_target(&mut connection, source).await?;
        let tables = snapshot(
            &mut connection,
            source,
            table.as_deref(),
            data,
            &mut writer,
            &progress,
        )
        .await?;
        writer.flush().await?;
        writer.get_ref().sync_all().await?;
        let bytes = writer.get_ref().metadata().await?.len();
        drop(writer);
        Ok::<_, anyhow::Error>((file, tables, bytes))
    };
    let staged = tokio::select! {
        result = tokio::time::timeout(DEADLINE, write) => result.map_err(|_| anyhow!(Rejected("Export timed out"))).and_then(|result|result),
        () = async {
            while progress.check(&job.session).is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } => Err(anyhow!(Rejected("Export cancelled"))),
    };
    let publish = async {
        let (file, tables, bytes) = staged?;
        job.record(risk, "dump-ready")
            .await
            .map_err(|_| Rejected("Cannot write database audit log"))?;
        progress.check(&job.session)?;
        file.persist_noclobber(&path).map_err(|error| {
            Rejected(if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                DESTINATION
            } else {
                FAILED
            })
        })?;
        Ok::<_, anyhow::Error>(Receipt {
            tables,
            rows: progress.completed(),
            bytes,
        })
    }
    .await;
    match publish {
        Ok(receipt) => {
            job.record(
                risk,
                &format!(
                    "dump-published-{target}-{}-{}",
                    receipt.tables, receipt.rows
                ),
            )
            .await
            .map_err(|_| {
                anyhow!("SQL file saved, but the final audit record could not be written")
            })?;
            Ok(receipt)
        }
        Err(error) => {
            let outcome = if progress.cancelled() {
                "cancelled"
            } else {
                "failed"
            };
            job.record(risk, &format!("dump-{outcome}-{target}"))
                .await?;
            bail!(
                error
                    .downcast_ref::<Rejected>()
                    .map_or(FAILED, |reason| reason.0)
            )
        }
    }
}

async fn tables(
    connection: &mut MySqlConnection,
    selected: Option<&str>,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut tables = BTreeMap::new();
    let mut rows = sqlx::query(
        "SELECT TABLE_NAME, ENGINE FROM information_schema.TABLES
         WHERE CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY) AND TABLE_TYPE='BASE TABLE'
         AND (? IS NULL OR CAST(TABLE_NAME AS BINARY) = CAST(? AS BINARY)) LIMIT 4097",
    )
    .bind(selected)
    .bind(selected)
    .fetch(&mut *connection);
    while let Some(row) = rows.try_next().await? {
        let name: String = row.try_get_unchecked(0)?;
        let engine: &str = row.try_get_unchecked(1)?;
        ensure!(
            engine.eq_ignore_ascii_case("InnoDB"),
            Rejected("Only InnoDB tables can be dumped consistently")
        );
        tables.insert(name, BTreeSet::new());
    }
    ensure!(
        (1..=4096).contains(&tables.len()),
        Rejected("Select between 1 and 4096 visible InnoDB tables")
    );
    Ok(tables)
}

type Output = BufWriter<tokio::fs::File>;

async fn snapshot(
    connection: &mut MySqlConnection,
    source: &Source,
    selected: Option<&str>,
    data: bool,
    writer: &mut Output,
    progress: &Progress,
) -> Result<usize> {
    connection
        .execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .await?;
    connection.execute("SET SESSION time_zone='+00:00', sql_quote_show_create=1, sql_mode='STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION,NO_AUTO_VALUE_ON_ZERO'").await?;
    connection
        .execute("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
        .await?;
    let mut pending = tables(connection, selected).await?;
    let count = pending.len();
    // Hold metadata locks before inspecting dependencies and reading definitions.
    for table in pending.keys() {
        let quoted = quote(source.engine, table)?;
        connection
            .execute(format!("SELECT * FROM {quoted} LIMIT 0").as_str())
            .await?;
    }
    ensure!(
        tables(connection, selected).await? == pending,
        Rejected("Table structure changed. Refresh and preview again")
    );
    let mut references = sqlx::query(
        "SELECT TABLE_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME
         FROM information_schema.KEY_COLUMN_USAGE WHERE CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY)
         AND REFERENCED_TABLE_NAME IS NOT NULL",
    )
    .fetch(&mut *connection);
    while let Some(row) = references.try_next().await? {
        let child: &str = row.try_get_unchecked(0)?;
        if let Some(parents) = pending.get_mut(child) {
            let database: &str = row.try_get_unchecked(1)?;
            ensure!(database == source.database, Rejected(DEPENDENCIES));
            parents.insert(row.try_get_unchecked(2)?);
        }
    }
    drop(references);
    let mut done = BTreeSet::new();
    while !pending.is_empty() {
        let before = done.len();
        for (table, parents) in &pending {
            if !parents.is_subset(&done) {
                continue;
            }
            let quoted = quote(source.engine, table)?;
            let row = sqlx::query(&format!("SHOW CREATE TABLE {quoted}"))
                .fetch_one(&mut *connection)
                .await?;
            let definition: &str = row.try_get_unchecked(1)?;
            ensure!(definition.len() <= MAX_CELL, Rejected(TOO_LARGE));
            ensure!(
                definition.starts_with(&format!("CREATE TABLE {quoted} ("))
                    && script::classify(source.engine, definition)
                        .is_ok_and(|risk| risk == Risk::Schema),
                Rejected(INVALID)
            );
            writer.write_all(definition.as_bytes()).await?;
            writer.write_all(b";\n").await?;
            if data {
                write_data(connection, source, table, &quoted, writer, progress).await?;
            }
            done.insert(table.clone());
        }
        ensure!(done.len() != before, Rejected(DEPENDENCIES));
        pending.retain(|name, _| !done.contains(name));
    }
    connection.execute("ROLLBACK").await?;
    Ok(count)
}

#[derive(Clone, Copy)]
enum Encoding {
    Float,
    Double,
    Number,
    Bytes,
    Json,
}

async fn write_data(
    connection: &mut MySqlConnection,
    source: &Source,
    table: &str,
    quoted: &str,
    writer: &mut Output,
    progress: &Progress,
) -> Result<()> {
    let mut columns = Vec::new();
    let mut encodings = Vec::new();
    let mut projection = Vec::new();
    let mut metadata = sqlx::query(
        "SELECT COLUMN_NAME, DATA_TYPE, EXTRA FROM information_schema.COLUMNS
         WHERE CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY) AND CAST(TABLE_NAME AS BINARY)=CAST(? AS BINARY)
         ORDER BY ORDINAL_POSITION",
    )
    .bind(table)
    .fetch(&mut *connection);
    while let Some(row) = metadata.try_next().await? {
        let extra: &str = row.try_get_unchecked(2)?;
        if extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED") {
            continue;
        }
        let name = quote(source.engine, row.try_get_unchecked::<&str, _>(0)?)?;
        let datatype: &str = row.try_get_unchecked(1)?;
        let encoding = match datatype {
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" | "year" => {
                Encoding::Number
            }
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" | "char"
            | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "date" | "datetime"
            | "timestamp" | "time" | "enum" | "set" | "bit" => Encoding::Bytes,
            "json" => Encoding::Json,
            "float" => Encoding::Float,
            "double" => Encoding::Double,
            _ => bail!(Rejected(INVALID)),
        };
        projection.push(match encoding {
            Encoding::Float | Encoding::Double => name.clone(),
            // Read the original bytes, before character_set_results conversion.
            _ => format!("LEFT(CAST({name} AS BINARY), {})", MAX_CELL + 1),
        });
        columns.push(name);
        encodings.push(encoding);
    }
    drop(metadata);
    ensure!(!columns.is_empty(), Rejected(INVALID));
    let prefix = format!("INSERT INTO {quoted} ({}) VALUES (", columns.join(", "));
    let select = format!("SELECT {} FROM {quoted}", projection.join(", "));
    // Text protocol can round floating-point values before they reach the client.
    let mut rows = sqlx::query(&select)
        .persistent(false)
        .fetch(&mut *connection);
    while let Some(row) = rows.try_next().await? {
        let mut sql = prefix.clone();
        for (index, encoding) in encodings.iter().enumerate() {
            if index != 0 {
                sql.push_str(", ");
            }
            if row.try_get_raw(index)?.is_null() {
                sql.push_str("NULL");
                continue;
            }
            if matches!(encoding, Encoding::Float | Encoding::Double) {
                let value = if matches!(encoding, Encoding::Float) {
                    f64::from(row.try_get::<f32, _>(index)?)
                } else {
                    row.try_get::<f64, _>(index)?
                };
                ensure!(value.is_finite(), Rejected(INVALID));
                write!(sql, "{value:e}")?;
                continue;
            }
            let bytes = row.try_get_unchecked::<&[u8], _>(index)?;
            ensure!(bytes.len() <= MAX_CELL, Rejected(TOO_LARGE));
            if matches!(encoding, Encoding::Number) {
                let number = std::str::from_utf8(bytes)?;
                ensure!(
                    number
                        .trim_start_matches('-')
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'.'),
                    Rejected(INVALID)
                );
                sql.push_str(number);
            } else {
                if matches!(encoding, Encoding::Json) {
                    sql.push_str("CAST(");
                }
                sql.push_str("X'");
                for byte in bytes {
                    write!(sql, "{byte:02X}")?;
                }
                sql.push('\'');
                if matches!(encoding, Encoding::Json) {
                    sql.push_str(" AS CHAR)");
                }
            }
            ensure!(sql.len() <= MAX_CELL, Rejected(TOO_LARGE));
        }
        sql.push(')');
        ensure!(sql.len() <= MAX_CELL, Rejected(TOO_LARGE));
        ensure!(
            script::classify(source.engine, &sql).is_ok_and(|risk| risk == Risk::Write),
            Rejected(INVALID)
        );
        writer.write_all(sql.as_bytes()).await?;
        writer.write_all(b";\n").await?;
        progress.completed.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}
