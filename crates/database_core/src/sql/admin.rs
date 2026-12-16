#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    CreateDatabase,
    EditDatabase,
    DropDatabase,
    CreateTable,
    DropTable(String),
    TruncateTable(String),
    RenameTable(String),
    CopyTable(String, bool),
}

pub fn is_system_database(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "mysql" | "sys" | "information_schema" | "performance_schema" | "ndbinfo"
    )
}

mod metadata;
#[cfg(test)]
mod tests;

use crate::{Actor, CAPACITY, Engine, Grant, Risk, Session, Source, audit};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use metadata::Snapshot;
use sha2::{Digest as _, Sha256};
use sqlx::{Executor as _, MySqlConnection};
use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;
use zeroize::Zeroizing;

const UNAVAILABLE: &str = "Database management requires a writable local user session";
const STALE: &str = "Database metadata changed. Reopen the dialog";
const UNKNOWN: &str = "Write outcome unknown. Refresh before retrying";
const PARTIAL: &str = "Target table created. Data copy not confirmed. Refresh before retrying";
const AUDIT: &str = "Cannot write database audit log";
const INVALID: &str = "Invalid database object name";
const AUDIT_AFTER_DISPATCH: &str = "Audit failed after dispatch. Refresh before retrying";

#[derive(Debug)]
struct MayHaveApplied(&'static str);

impl std::fmt::Display for MayHaveApplied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for MayHaveApplied {}

#[derive(PartialEq, Eq)]
enum Stage {
    Checking,
    Dispatched,
    Copying,
}

pub const COLUMN_TYPES: &[&str] = &[
    "BIGINT",
    "INT",
    "SMALLINT",
    "TINYINT",
    "BOOLEAN",
    "VARCHAR",
    "CHAR",
    "TEXT",
    "LONGTEXT",
    "DECIMAL",
    "DOUBLE",
    "DATE",
    "DATETIME",
    "TIMESTAMP",
    "TIME",
    "BLOB",
    "JSON",
];

pub struct Column {
    pub name: String,
    pub data_type: String,
    pub primary: bool,
    pub required: bool,
    pub auto_increment: bool,
}

#[derive(Default)]
pub struct Draft {
    pub name: String,
    pub charset: String,
    pub collation: String,
    pub columns: Vec<Column>,
}

pub struct Inspection {
    session: Session,
    action: Action,
    audit: PathBuf,
    snapshot: Snapshot,
}

pub struct Plan {
    inspection: Arc<Inspection>,
    statement: String,
    insert: Option<String>,
    destination: String,
}

fn identifier(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name.trim() == name
            && name.chars().count() <= 64
            && !name.chars().any(|ch| {
                ch.is_control() || ch > '\u{ffff}' ||
                matches!(ch, '.' | '/' | '\\' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            }),
        INVALID
    );
    super::quote(Engine::Mysql, name)
}

fn database_name(name: &str) -> Result<String> {
    ensure!(
        !is_system_database(name) && !name.contains(['@', ':', '?', '#']),
        INVALID
    );
    identifier(name)
}

impl Action {
    pub fn database_may_be_dropped(&self, result: &Result<()>) -> bool {
        self == &Self::DropDatabase
            && (result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(|error| error.is::<MayHaveApplied>()))
    }

    pub fn table(&self) -> Option<&str> {
        match self {
            Self::DropTable(table)
            | Self::TruncateTable(table)
            | Self::RenameTable(table)
            | Self::CopyTable(table, _) => Some(table),
            _ => None,
        }
    }

    pub fn confirmation(&self, source: &Source) -> Option<String> {
        match self {
            Self::DropDatabase => Some(source.database.clone()),
            Self::DropTable(table) | Self::TruncateTable(table) => {
                Some(format!("{}.{table}", source.database))
            }
            _ => None,
        }
    }

    fn check(&self, session: &Session, actor: Actor) -> Result<()> {
        let source = session.source();
        ensure!(
            actor == Actor::User
                && session.active()
                && session.grant() == Grant::None
                && !source.production
                && !source.read_only
                && matches!(source.engine, Engine::Mysql | Engine::Mariadb),
            UNAVAILABLE
        );
        source.validate()?;
        if !source.database.is_empty() || !matches!(self, Self::CreateDatabase) {
            database_name(&source.database)?;
        }
        if let Some(table) = self.table() {
            identifier(table)?;
        }
        Ok(())
    }

    fn audit_tag(&self) -> &'static str {
        match self {
            Self::CreateDatabase => "create-database",
            Self::EditDatabase => "edit-database",
            Self::DropDatabase => "drop-database",
            Self::CreateTable => "create-table",
            Self::DropTable(_) => "drop-table",
            Self::TruncateTable(_) => "truncate-table",
            Self::RenameTable(_) => "rename-table",
            Self::CopyTable(_, false) => "copy-structure",
            Self::CopyTable(_, true) => "copy-with-data",
        }
    }

    fn target_digest(&self, source: &Source, destination: &str) -> String {
        let (database, destination) = match self {
            Self::CreateDatabase => (destination, ""),
            Self::CreateTable | Self::RenameTable(_) | Self::CopyTable(_, _) => {
                (source.database.as_str(), destination)
            }
            _ => (source.database.as_str(), ""),
        };
        let mut hash = Sha256::new();
        hash.update(source.id.as_bytes());
        for field in [
            self.audit_tag(),
            database,
            self.table().unwrap_or_default(),
            destination,
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
}

fn column_type(input: &str, varchar_limit: u16) -> Result<String> {
    const NUMBER: &str = "Use whole numbers for length, precision and scale";
    let number = |value: &str| -> Result<u16> {
        ensure!(
            (1..=5).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit()),
            NUMBER
        );
        value.parse().context(NUMBER)
    };
    let (kind, arguments) = match input.split_once('(') {
        Some((kind, rest)) => (kind, Some(rest.strip_suffix(')').context(NUMBER)?)),
        None => (input, None),
    };
    ensure!(COLUMN_TYPES.contains(&kind), "Unsupported column type");
    match kind {
        "VARCHAR" | "CHAR" => {
            let length = number(arguments.context(NUMBER)?)?;
            if kind == "CHAR" {
                ensure!(
                    (1..=255).contains(&length),
                    "Use a CHAR length from 1 to 255"
                );
            } else {
                ensure!(
                    (1..=varchar_limit).contains(&length),
                    "Invalid VARCHAR length for this character set"
                );
            }
            Ok(format!("{kind}({length})"))
        }
        "DECIMAL" => {
            let (precision, scale) = arguments
                .and_then(|values| values.split_once(','))
                .context(NUMBER)?;
            let (precision, scale) = (number(precision)?, number(scale)?);
            ensure!(
                (1..=65).contains(&precision) && scale <= 30 && scale <= precision,
                "Use precision 1–65 and scale 0–30, up to the precision"
            );
            Ok(format!("DECIMAL({precision},{scale})"))
        }
        _ if arguments.is_none() => Ok(kind.to_owned()),
        _ => bail!("Unsupported column type"),
    }
}

fn create_columns(columns: &[Column], varchar_limit: u16) -> Result<String> {
    ensure!(
        (1..=128).contains(&columns.len()),
        "Add between 1 and 128 columns"
    );
    let mut names = HashSet::new();
    let mut declarations = Vec::new();
    let mut keys = Vec::new();
    for column in columns {
        let name = identifier(&column.name)?;
        let data_type = column_type(&column.data_type, varchar_limit)?;
        ensure!(names.insert(name.to_lowercase()), "Duplicate column name");
        let null = if column.primary || column.required {
            "NOT NULL"
        } else {
            "NULL"
        };
        let auto = if column.auto_increment {
            ensure!(
                keys.is_empty()
                    && column.primary
                    && matches!(
                        data_type.as_str(),
                        "BIGINT" | "INT" | "SMALLINT" | "TINYINT"
                    ),
                "Auto increment requires the first primary key column to be an integer"
            );
            " AUTO_INCREMENT"
        } else {
            ""
        };
        declarations.push(format!("{name} {data_type} {null}{auto}"));
        if column.primary {
            keys.push(name);
        }
    }
    if !keys.is_empty() {
        declarations.push(format!("PRIMARY KEY ({})", keys.join(", ")));
    }
    Ok(declarations.join(",\n  "))
}

pub async fn inspect(
    session: Session,
    actor: Actor,
    action: Action,
    path: PathBuf,
    secret: Zeroizing<String>,
) -> Result<Arc<Inspection>> {
    let id = Uuid::new_v4();
    let checked = action.check(&session, actor);
    let status = if checked.is_ok() {
        "admin-inspect"
    } else {
        "admin-denied"
    };
    let status = format!(
        "{status} operation={} target={}",
        action.audit_tag(),
        action.target_digest(session.source(), "")
    );
    audit(&path, id, &session, actor, Some(Risk::Metadata), &status)
        .await
        .map_err(|_| anyhow!(AUDIT))?;
    checked?;
    let _permit = CAPACITY
        .try_acquire()
        .map_err(|_| anyhow!("Too many active database requests"))?;
    let snapshot = timeout(Duration::from_secs(15), async {
        let endpoint = crate::transport::open(session.source()).await?;
        let mut connection = super::open_mysql(&endpoint, &secret).await?;
        Snapshot::read(&mut connection, &session, &action).await
    })
    .await
    .map_err(|_| anyhow!("Database timed out. Server work may continue"))?
    .map_err(|error| {
        if error.is::<sqlx::Error>() {
            anyhow!("Cannot read database metadata. Check the connection and permissions")
        } else {
            error
        }
    })?;
    action.check(&session, actor)?;
    Ok(Arc::new(Inspection {
        session,
        action,
        audit: path,
        snapshot,
    }))
}

impl Inspection {
    pub fn defaults(&self) -> (&str, &str) {
        (&self.snapshot.charset, &self.snapshot.collation)
    }

    pub fn collations(&self) -> &[(String, String)] {
        &self.snapshot.collations
    }

    pub fn visible_objects(&self) -> usize {
        self.snapshot.object_count
    }

    pub fn triggers(&self) -> &[String] {
        &self.snapshot.triggers
    }

    pub fn plan(self: &Arc<Self>, draft: Draft) -> Result<Plan> {
        self.action.check(&self.session, Actor::User)?;
        let source = self.session.source();
        let database = &source.database;
        let target = |name: &str| -> Result<String> {
            Ok(format!(
                "{}.{}",
                database_name(database)?,
                identifier(name)?
            ))
        };
        let mut insert = None;
        let statement = match &self.action {
            Action::CreateDatabase | Action::EditDatabase => {
                let pair = (draft.charset, draft.collation);
                ensure!(
                    self.snapshot.collations.contains(&pair),
                    "Select a matching character set and collation"
                );
                let (verb, name) = if self.action == Action::EditDatabase {
                    ensure!(
                        (pair.0.as_str(), pair.1.as_str()) != self.defaults(),
                        "Choose different database defaults"
                    );
                    ("ALTER", database)
                } else {
                    ("CREATE", &draft.name)
                };
                format!(
                    "{verb} DATABASE {} DEFAULT CHARACTER SET {} COLLATE {}",
                    database_name(name)?,
                    pair.0,
                    pair.1
                )
            }
            Action::DropDatabase => format!("DROP DATABASE {}", database_name(database)?),
            Action::CreateTable => format!(
                "CREATE TABLE {} (\n  {}\n) ENGINE=InnoDB",
                target(&draft.name)?,
                create_columns(&draft.columns, self.snapshot.varchar_limit)?
            ),
            Action::DropTable(name) => format!("DROP TABLE {}", target(name)?),
            Action::TruncateTable(name) => format!("TRUNCATE TABLE {}", target(name)?),
            Action::RenameTable(name) | Action::CopyTable(name, _) => {
                ensure!(name != &draft.name, "Choose a different table name");
                let from = target(name)?;
                let to = target(&draft.name)?;
                if let Action::CopyTable(_, data) = self.action {
                    if data {
                        let fields = self.snapshot.copy_columns.join(", ");
                        ensure!(!fields.is_empty(), "No writable columns to copy");
                        insert = Some(format!(
                            "INSERT INTO {to} ({fields}) SELECT {fields} FROM {from}"
                        ));
                    }
                    format!("CREATE TABLE {to} LIKE {from}")
                } else {
                    format!("RENAME TABLE {from} TO {to}")
                }
            }
        };
        Ok(Plan {
            inspection: self.clone(),
            statement,
            insert,
            destination: draft.name,
        })
    }
}

impl Plan {
    pub fn preview(&self) -> String {
        match &self.insert {
            Some(insert) => format!("{};\n{insert};", self.statement),
            None => format!("{};", self.statement),
        }
    }

    async fn record(&self, id: Uuid, status: &str) -> Result<()> {
        let inspection = &self.inspection;
        let target = inspection
            .action
            .target_digest(inspection.session.source(), &self.destination);
        let status = format!(
            "admin-{}-{status} target={target}",
            inspection.action.audit_tag()
        );
        audit(
            &inspection.audit,
            id,
            &inspection.session,
            Actor::User,
            Some(Risk::Schema),
            &status,
        )
        .await
        .map_err(|_| anyhow!(AUDIT))
    }

    pub async fn execute(
        self,
        secret: Zeroizing<String>,
        confirmation: String,
        approved: bool,
    ) -> Result<()> {
        let id = Uuid::new_v4();
        let inspection = &self.inspection;
        self.record(id, "requested").await?;
        if !approved
            || inspection
                .action
                .confirmation(inspection.session.source())
                .is_some_and(|target| target != confirmation)
        {
            self.record(id, "declined").await?;
            bail!("Change not approved");
        }
        // The write and its final audit must survive a dropped UI waiter.
        tokio::spawn(async move {
            self.record(id, "approved-dispatch").await?;
            let mut stage = Stage::Checking;
            let result = timeout(Duration::from_secs(60), self.dispatch(&secret, &mut stage))
                .await
                .map_err(|_| {
                    if stage == Stage::Checking {
                        anyhow!("Database timed out. Server work may continue")
                    } else {
                        anyhow!(MayHaveApplied(UNKNOWN))
                    }
                })
                .and_then(|result| result);
            let status = match &result {
                Ok(()) => "completed",
                Err(_) if stage == Stage::Copying => "partial",
                Err(error) if error.is::<MayHaveApplied>() => "unknown",
                Err(_) => "rejected",
            };
            self.record(id, status).await.map_err(|_| {
                if status == "rejected" {
                    anyhow!(AUDIT)
                } else {
                    anyhow!(MayHaveApplied(AUDIT_AFTER_DISPATCH))
                }
            })?;
            if stage == Stage::Copying && result.is_err() {
                bail!(PARTIAL);
            }
            result
        })
        .await
        .map_err(|_| anyhow!(MayHaveApplied(UNKNOWN)))?
    }

    async fn dispatch(&self, secret: &str, stage: &mut Stage) -> Result<()> {
        let _permit = CAPACITY
            .try_acquire()
            .map_err(|_| anyhow!("Too many active database requests"))?;
        let inspection = &self.inspection;
        let session = &inspection.session;
        inspection.action.check(session, Actor::User)?;
        let endpoint = crate::transport::open(session.source())
            .await
            .map_err(|_| anyhow!("Cannot connect to database"))?;
        let mut connection = super::open_mysql(&endpoint, secret)
            .await
            .map_err(|_| anyhow!("Cannot connect to database"))?;
        self.verify(&mut connection).await?;
        if self.insert.is_some() {
            ensure!(
                super::mysql_can_inspect_triggers(&mut connection, &self.destination)
                    .await
                    .map_err(|_| anyhow!("Database permission denied"))?,
                "Copying data requires permission to inspect destination triggers"
            );
            ensure!(session.active(), STALE);
        }
        *stage = Stage::Dispatched;
        if inspection.action == Action::EditDatabase {
            // MySQL 8.4 rejects prepared ALTER DATABASE with ER_UNSUPPORTED_PS.
            // The statement contains only a quoted identifier and server-listed tokens.
            connection
                .execute(self.statement.as_str())
                .await
                .map_err(change_error)?;
        } else {
            sqlx::query(&self.statement)
                .execute(&mut connection)
                .await
                .map_err(change_error)?;
        }
        if let Some(insert) = &self.insert {
            *stage = Stage::Copying;
            self.copy_data(&mut connection, insert).await?;
        }
        Ok(())
    }

    async fn verify(&self, connection: &mut MySqlConnection) -> Result<()> {
        let inspection = &self.inspection;
        let current = Snapshot::read(connection, &inspection.session, &inspection.action)
            .await
            .map_err(|_| anyhow!(STALE))?;
        ensure!(current == inspection.snapshot, STALE);
        inspection.action.check(&inspection.session, Actor::User)
    }

    async fn copy_data(&self, connection: &mut MySqlConnection, insert: &str) -> Result<()> {
        use sqlx::Connection as _;

        // CREATE TABLE commits implicitly. Hold metadata locks for both tables
        // while checking the new destination and copying into it.
        let source = self.inspection.action.table().context(STALE)?;
        let mut transaction = connection.begin().await?;
        for name in [source, &self.destination] {
            let lock = format!("SELECT 1 FROM {} LIMIT 0", identifier(name)?);
            transaction.execute(lock.as_str()).await?;
        }
        self.verify(&mut transaction).await?;
        ensure!(
            metadata::copy_columns(&mut transaction, &self.destination).await?
                == self.inspection.snapshot.copy_columns
                && super::mysql_can_inspect_triggers(&mut transaction, &self.destination).await?
                && sqlx::query(
                    "SELECT 1 FROM information_schema.TABLES WHERE BINARY TABLE_SCHEMA=BINARY DATABASE()
                    AND BINARY TABLE_NAME=BINARY ? AND TABLE_TYPE='BASE TABLE' AND ENGINE='InnoDB'
                    AND NOT EXISTS (SELECT 1 FROM information_schema.TRIGGERS
                        WHERE BINARY TRIGGER_SCHEMA=BINARY DATABASE() AND BINARY EVENT_OBJECT_TABLE=BINARY ?)"
                )
                .bind(&self.destination)
                .bind(&self.destination)
                .fetch_optional(&mut *transaction)
                .await?
                .is_some(),
            STALE
        );
        transaction.execute("SET SESSION sql_mode = CONCAT_WS(',', NULLIF(@@SESSION.sql_mode, ''), 'NO_AUTO_VALUE_ON_ZERO', 'STRICT_ALL_TABLES')").await?;
        ensure!(self.inspection.session.active(), STALE);
        sqlx::query(insert).execute(&mut *transaction).await?;
        ensure!(self.inspection.session.active(), STALE);
        transaction.commit().await?;
        Ok(())
    }
}

fn change_error(error: sqlx::Error) -> anyhow::Error {
    let sqlx::Error::Database(error) = error else {
        return anyhow!(MayHaveApplied(UNKNOWN));
    };
    let number = error
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(sqlx::mysql::MySqlDatabaseError::number);
    anyhow!(match number {
        Some(1007 | 1050) => "The destination already exists",
        Some(1008..=1010) => return anyhow!(MayHaveApplied(UNKNOWN)),
        Some(1044 | 1045 | 1142 | 1227) => "Database permission denied",
        Some(1217 | 1451 | 1701 | 3730) => "Another table references this table",
        Some(1205 | 1213) => "Database is busy. Refresh before retrying",
        _ => "Database change failed. Refresh before retrying",
    })
}
