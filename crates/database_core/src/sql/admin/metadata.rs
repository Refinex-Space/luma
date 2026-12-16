use super::{Action, STALE, identifier};
use crate::{Engine, Session};
use anyhow::{Context as _, Result, ensure};
use futures::TryStreamExt as _;
use sha2::{Digest as _, Sha256};
use sqlx::{Executor as _, MySqlConnection, Row as _, mysql::MySqlRow};

#[derive(PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) charset: String,
    pub(super) collation: String,
    pub(super) collations: Vec<(String, String)>,
    pub(super) object_count: usize,
    pub(super) copy_columns: Vec<String>,
    pub(super) triggers: Vec<String>,
    pub(super) varchar_limit: u16,
    fingerprint: [u8; 32],
}

fn text(row: &MySqlRow, index: usize) -> Result<String> {
    // MySQL 8 reports many information_schema text fields as binary.
    Ok(
        std::str::from_utf8(row.try_get_unchecked::<&[u8], _>(index)?)
            .context("Invalid database metadata")?
            .to_owned(),
    )
}

fn token(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
}

fn hash_row(hash: &mut Sha256, row: &MySqlRow) -> Result<()> {
    for index in 0..row.len() {
        let bytes = row.try_get_unchecked::<Option<&[u8]>, _>(index)?;
        if let Some(bytes) = bytes {
            hash.update(bytes.len().to_be_bytes());
            hash.update(bytes);
        } else {
            hash.update(usize::MAX.to_be_bytes());
        }
    }
    Ok(())
}

async fn database_objects(connection: &mut MySqlConnection, hash: &mut Sha256) -> Result<usize> {
    let mut count = 0;
    for statement in [
        "SELECT TABLE_NAME, TABLE_TYPE, ENGINE, CAST(CREATE_TIME AS CHAR), TABLE_COLLATION
         FROM information_schema.TABLES WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() ORDER BY BINARY TABLE_NAME",
        "SELECT ROUTINE_NAME, ROUTINE_TYPE, CAST(LAST_ALTERED AS CHAR)
         FROM information_schema.ROUTINES WHERE BINARY ROUTINE_SCHEMA=BINARY DATABASE() ORDER BY BINARY ROUTINE_NAME, ROUTINE_TYPE",
        "SELECT EVENT_NAME, CAST(LAST_ALTERED AS CHAR)
         FROM information_schema.EVENTS WHERE BINARY EVENT_SCHEMA=BINARY DATABASE() ORDER BY BINARY EVENT_NAME",
        "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_STATEMENT
         FROM information_schema.TRIGGERS WHERE BINARY TRIGGER_SCHEMA=BINARY DATABASE() ORDER BY BINARY TRIGGER_NAME",
    ] {
        hash.update(statement.as_bytes());
        let mut rows = connection.fetch(statement);
        while let Some(row) = rows.try_next().await? {
            hash_row(hash, &row)?;
            count += 1;
        }
    }
    let mut columns = connection.fetch(
        "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE,
        COLUMN_DEFAULT, EXTRA, GENERATION_EXPRESSION FROM information_schema.COLUMNS
        WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() ORDER BY BINARY TABLE_NAME, ORDINAL_POSITION",
    );
    while let Some(row) = columns.try_next().await? {
        hash_row(hash, &row)?;
    }
    Ok(count)
}

async fn table_identity(
    connection: &mut MySqlConnection,
    table: &str,
    version: &str,
    hash: &mut Sha256,
) -> Result<()> {
    // CREATE_TIME only has second precision. Include the physical id when the
    // account can read the InnoDB catalog (requires PROCESS).
    let catalog = if version.contains("MariaDB") || version.starts_with("5.") {
        "INNODB_SYS_TABLES"
    } else {
        "INNODB_TABLES"
    };
    let query = format!(
        "SELECT CAST(TABLE_ID AS CHAR) FROM information_schema.{catalog}
        WHERE BINARY NAME=BINARY CONCAT(DATABASE(), '/', ?)"
    );
    match sqlx::query(&query)
        .bind(table)
        .fetch_optional(connection)
        .await
    {
        Ok(Some(row)) => hash_row(hash, &row)?,
        Ok(None) => {}
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42000") => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) async fn copy_columns(
    connection: &mut MySqlConnection,
    table: &str,
) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT COLUMN_NAME FROM information_schema.COLUMNS
        WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND BINARY TABLE_NAME=BINARY ?
        AND COALESCE(GENERATION_EXPRESSION,'')='' ORDER BY ORDINAL_POSITION",
    )
    .bind(table)
    .fetch_all(connection)
    .await?;
    rows.iter().map(|row| identifier(&text(row, 0)?)).collect()
}

impl Snapshot {
    pub(super) async fn read(
        connection: &mut MySqlConnection,
        session: &Session,
        action: &Action,
    ) -> Result<Self> {
        let source = session.source();
        let mut hash = Sha256::new();
        let row = connection
            .fetch_one(
                "SELECT COALESCE(DATABASE(), ''), VERSION(), @@hostname,
            @@server_id, CURRENT_USER(), @@SESSION.sql_mode, @@lower_case_table_names,
            @@SESSION.foreign_key_checks, @@SESSION.unique_checks, @@SESSION.sql_quote_show_create,
            @@character_set_server, @@collation_server",
            )
            .await?;
        let version = text(&row, 1)?;
        ensure!(
            text(&row, 0)? == source.database
                && (source.engine == Engine::Mariadb) == version.contains("MariaDB"),
            STALE
        );
        ensure!(
            text(&row, 7)? == "1" && text(&row, 8)? == "1" && text(&row, 9)? == "1",
            "The server cannot enforce this constraint"
        );
        hash_row(&mut hash, &row)?;
        if source.engine == Engine::Mysql {
            hash_row(
                &mut hash,
                &connection.fetch_one("SELECT @@server_uuid").await?,
            )?;
        }
        let (charset, collation) = if *action == Action::CreateDatabase {
            (text(&row, 10)?, text(&row, 11)?)
        } else {
            let current = connection
                .fetch_one(
                    "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME
                FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME=BINARY DATABASE()",
                )
                .await?;
            let statement = format!("SHOW CREATE DATABASE {}", identifier(&source.database)?);
            hash_row(&mut hash, &connection.fetch_one(statement.as_str()).await?)?;
            (text(&current, 0)?, text(&current, 1)?)
        };
        let varchar_limit = if *action == Action::CreateTable {
            // The server checks full row size. Reserve the two-byte VARCHAR prefix
            // here to reject a single oversized column before implicit conversion.
            let bytes: i64 = sqlx::query_scalar(
                "SELECT CAST(MAXLEN AS SIGNED)
                FROM information_schema.CHARACTER_SETS WHERE CHARACTER_SET_NAME=?",
            )
            .bind(&charset)
            .fetch_one(&mut *connection)
            .await?;
            let bytes = u16::try_from(bytes).context(STALE)?;
            65_533_u16.checked_div(bytes).context(STALE)?.min(65_532)
        } else {
            0
        };
        let mut collations = Vec::new();
        if matches!(action, Action::CreateDatabase | Action::EditDatabase) {
            // MariaDB shares UCA collations across character sets and reports
            // only a short name in COLLATIONS, without a character set.
            let full_names = source.engine == Engine::Mariadb
                && connection
                    .fetch_optional(
                        "SELECT 1 FROM information_schema.COLUMNS
                    WHERE TABLE_SCHEMA='information_schema'
                    AND TABLE_NAME='COLLATION_CHARACTER_SET_APPLICABILITY'
                    AND COLUMN_NAME='FULL_COLLATION_NAME'",
                    )
                    .await?
                    .is_some();
            let statement = if full_names {
                "SELECT CHARACTER_SET_NAME, FULL_COLLATION_NAME
                 FROM information_schema.COLLATION_CHARACTER_SET_APPLICABILITY
                 ORDER BY CHARACTER_SET_NAME, IS_DEFAULT DESC, FULL_COLLATION_NAME"
            } else {
                "SELECT CHARACTER_SET_NAME, COLLATION_NAME FROM information_schema.COLLATIONS
                WHERE CHARACTER_SET_NAME IS NOT NULL AND IS_COMPILED='Yes'
                ORDER BY CHARACTER_SET_NAME, IS_DEFAULT DESC, COLLATION_NAME"
            };
            let rows = connection.fetch_all(statement).await?;
            for row in rows {
                let pair = (text(&row, 0)?, text(&row, 1)?);
                if token(&pair.0) && token(&pair.1) {
                    collations.push(pair);
                }
            }
            ensure!(
                !collations.is_empty(),
                "Cannot read database metadata. Check the connection and permissions"
            );
        }
        let object_count = if *action == Action::DropDatabase {
            database_objects(connection, &mut hash).await?
        } else {
            0
        };
        let mut columns = Vec::new();
        let mut triggers = Vec::new();
        if let Some(table) = action.table() {
            let row = sqlx::query("SELECT TABLE_TYPE, ENGINE, CAST(CREATE_TIME AS CHAR)
                FROM information_schema.TABLES WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND BINARY TABLE_NAME=BINARY ?")
                .bind(table).fetch_optional(&mut *connection).await?.context(STALE)?;
            ensure!(text(&row, 0)? == "BASE TABLE", "Select a base table");
            hash_row(&mut hash, &row)?;
            let show = format!("SHOW CREATE TABLE {}", identifier(table)?);
            let ddl = connection.fetch_one(show.as_str()).await?;
            ensure!(
                text(&ddl, 1)?.starts_with("CREATE TABLE "),
                "Select a base table"
            );
            hash_row(&mut hash, &ddl)?;
            let innodb = text(&row, 1)?.eq_ignore_ascii_case("InnoDB");
            if innodb {
                table_identity(connection, table, &version, &mut hash).await?;
            }
            if matches!(action, Action::DropTable(_) | Action::RenameTable(_)) {
                ensure!(
                    super::super::mysql_can_inspect_triggers(connection, table).await?,
                    "This change requires permission to inspect table triggers"
                );
                let mut rows = sqlx::query(
                    "SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION,
                    ACTION_ORDER, ACTION_STATEMENT, SQL_MODE, DEFINER, CHARACTER_SET_CLIENT,
                    COLLATION_CONNECTION, DATABASE_COLLATION, CAST(CREATED AS CHAR)
                    FROM information_schema.TRIGGERS WHERE BINARY TRIGGER_SCHEMA=BINARY DATABASE()
                    AND BINARY EVENT_OBJECT_TABLE=BINARY ? ORDER BY BINARY TRIGGER_NAME",
                )
                .bind(table)
                .fetch(&mut *connection);
                while let Some(row) = rows.try_next().await? {
                    hash_row(&mut hash, &row)?;
                    triggers.push(identifier(&text(&row, 0)?)?);
                }
            }
            if let Action::CopyTable(_, data) = action {
                ensure!(innodb, "Table copy requires InnoDB");
                if *data {
                    columns = copy_columns(connection, table).await?;
                }
            }
        }
        Ok(Self {
            charset,
            collation,
            collations,
            copy_columns: columns,
            triggers,
            varchar_limit,
            object_count,
            fingerprint: hash.finalize().into(),
        })
    }
}
