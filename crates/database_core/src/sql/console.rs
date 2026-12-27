use std::{
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail, ensure};
use sqlparser::{
    ast::{FromTable, Statement as Parsed, TableFactor, TableObject},
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
    tokenizer::{Location, Token, Tokenizer},
};
use sqlx::{Executor, Statement};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit, watch};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    check_sqlite_target, collect_page, headers, mysql_cell, open_mysql, open_postgres, open_sqlite,
    postgres_cell, quote, sqlite_cell,
};
use crate::{
    Actor, CAPACITY, Engine, MAX_CELL, Operation, Page, Request, Risk, Session, Source, audit,
};

impl Source {
    /// Re-run a bounded slice of a read-only console result. The editor text and
    /// original operation remain unchanged for history, export and other tabs.
    pub fn query_page(&self, sql: &str, skipped: u64) -> Option<Operation> {
        use sqlparser::ast::{Expr, LimitClause, SetExpr, Value};
        fn select_only(body: &SetExpr) -> bool {
            match body {
                SetExpr::Select(_) => true,
                SetExpr::SetOperation { left, right, .. } => {
                    select_only(left) && select_only(right)
                }
                _ => false,
            }
        }
        fn literal(expr: &Expr) -> Option<u64> {
            let Expr::Value(value) = expr else {
                return None;
            };
            let Value::Number(digits, false) = &value.value else {
                return None;
            };
            if !digits.bytes().all(|value| value.is_ascii_digit()) {
                return None;
            }
            digits.parse().ok()
        }
        let dialect: &dyn Dialect = match self.engine {
            Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
            Engine::Sqlite => &SQLiteDialect {},
            Engine::Postgres => &PostgreSqlDialect {},
            _ => return None,
        };
        if self.risk(&Operation::Query(sql.to_owned())).ok()? != Risk::Read {
            return None;
        }
        let sql = sql
            .trim()
            .strip_suffix(';')
            .unwrap_or(sql.trim())
            .trim_end();
        let statements = Parser::new(dialect)
            .with_recursion_limit(32)
            .try_with_sql(sql)
            .ok()?
            .parse_statements()
            .ok()?;
        let [Parsed::Query(query)] = statements.as_slice() else {
            return None;
        };
        if query.fetch.is_some() || !select_only(&query.body) {
            return None;
        }
        let (body, first, count) = if let Some(clause) = &query.limit_clause {
            let (first, count) = match clause {
                LimitClause::LimitOffset {
                    limit: Some(limit),
                    offset,
                    limit_by,
                } if limit_by.is_empty() => {
                    let first = match offset {
                        None => 0,
                        Some(offset) => literal(&offset.value)?,
                    };
                    (first, literal(limit)?)
                }
                LimitClause::OffsetCommaLimit { offset, limit } => {
                    (literal(offset)?, literal(limit)?)
                }
                _ => return None,
            };
            // Only replace a plain terminal clause confirmed by the dialect AST.
            // Reformatting the whole AST can change quoted names and SQL literals.
            let position = sql.to_ascii_lowercase().rfind("limit")?;
            let normalize = |value: &str| {
                value
                    .split_ascii_whitespace()
                    .collect::<String>()
                    .to_ascii_uppercase()
            };
            if normalize(sql.get(position..)?) != normalize(&clause.to_string()) {
                return None;
            }
            (sql.get(..position)?.trim_end(), first, count)
        } else {
            (sql, 0, u64::MAX)
        };
        let offset = first.checked_add(skipped)?;
        let count = count.checked_sub(skipped)?.min(crate::MAX_ROWS as u64 + 1);
        if count == 0 || offset > i64::MAX as u64 {
            return None;
        }
        let operation = Operation::Query(format!("{body} LIMIT {count} OFFSET {offset}"));
        (self.risk(&operation).ok()? == Risk::Read).then_some(operation)
    }
}

pub fn sql_statement_ranges(engine: Engine, sql: &str) -> Result<Vec<Range<usize>>> {
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        _ => bail!("SQL dialect unavailable"),
    };
    ensure!(
        sql.len() <= MAX_CELL && !sql.contains("/*!") && !sql.to_ascii_uppercase().contains("/*M!"),
        "Invalid or oversized SQL script"
    );
    let tokens = Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map_err(|_| anyhow!("Invalid SQL tokens"))?;
    ensure!(
        tokens.len() <= 4096
            && !tokens
                .iter()
                .any(|entry| matches!(entry.token, Token::CopyData { .. })),
        "Invalid or oversized SQL script"
    );
    if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        // DELIMITER is a client command. Sending any prefix before recognizing
        // it can commit writes from a routine body as individual statements.
        let mut start = true;
        for entry in &tokens {
            if matches!(entry.token, Token::Whitespace(_)) {
                continue;
            }
            ensure!(
                !(start
                    && matches!(&entry.token, Token::Word(word) if word.quote_style.is_none()
                    && word.value.eq_ignore_ascii_case("delimiter"))),
                "Select one statement to run"
            );
            start = entry.token == Token::SemiColon;
        }
    }
    let mut delimiters = tokens
        .iter()
        .filter(|entry| entry.token == Token::SemiColon)
        .map(|entry| entry.span.start)
        .peekable();
    let mut at = Location::new(1, 1);
    let mut start = 0;
    let mut ranges = Vec::new();
    for (byte, ch) in sql.char_indices().chain(std::iter::once((sql.len(), '\0'))) {
        if byte == sql.len() || delimiters.peek() == Some(&at) {
            delimiters.next();
            let text = sql
                .get(start..byte)
                .ok_or_else(|| anyhow!("Invalid SQL tokens"))?;
            if !text.trim().is_empty() {
                let left = start + text.len() - text.trim_start().len();
                ranges.push(left..start + text.trim_end().len());
                ensure!(ranges.len() <= 16, "Run at most 16 statements at once");
            }
            start = byte + 1;
        }
        if ch == '\n' {
            at.line += 1;
            at.column = 1;
        } else {
            at.column += 1;
        }
    }
    ensure!(!ranges.is_empty(), "Enter a query");
    Ok(ranges)
}

struct Driver {
    connection: Connection,
    _endpoint: crate::transport::Endpoint,
}

enum Connection {
    Sqlite(sqlx::SqliteConnection),
    Postgres(sqlx::PgConnection),
    Mysql(sqlx::MySqlConnection),
}

enum Target {
    Sqlite(Arc<AtomicBool>),
    Postgres(i32, String),
    Mysql(u64, String),
}

impl Target {
    async fn cancel(&self, source: &Source, secret: &str) -> Result<()> {
        if let Self::Sqlite(cancel) = self {
            cancel.store(true, Ordering::Release);
            return Ok(());
        }
        let route = crate::transport::open(source).await?;
        match self {
            Self::Postgres(pid, name) => {
                let mut connection = open_postgres(&route, secret, "Luma Database cancel").await?;
                let signalled: bool = sqlx::query_scalar(
                    "SELECT pg_catalog.pg_cancel_backend(pid)
                    FROM pg_catalog.pg_stat_activity WHERE pid=$1 AND application_name=$2
                    AND datname=current_database() AND usename=current_user AND state='active'",
                )
                .bind(*pid)
                .bind(name)
                .fetch_one(&mut connection)
                .await?;
                ensure!(signalled, "Cancel request not accepted");
            }
            Self::Mysql(id, marker) => {
                let mut connection = open_mysql(&route, secret).await?;
                // Never kill a bare thread ID. A tunnel or proxy can put the second
                // connection on another server with overlapping connection numbers.
                sqlx::query("SELECT ID FROM information_schema.PROCESSLIST WHERE ID=? AND DB=DATABASE() AND LOCATE(?,INFO)=1")
                    .bind(*id).bind(marker).fetch_one(&mut connection).await?;
                connection
                    .execute(format!("KILL QUERY {id}").as_str())
                    .await?;
            }
            Self::Sqlite(_) => {}
        }
        Ok(())
    }
}

pub(super) async fn transactional_mysql(
    connection: &mut sqlx::MySqlConnection,
    sql: &str,
) -> Result<String> {
    let statements = Parser::new(&MySqlDialect {})
        .with_recursion_limit(32)
        .try_with_sql(sql)?
        .parse_statements()?;
    let table = match statements.as_slice() {
        [Parsed::Insert(insert)] => match &insert.table {
            TableObject::TableName(name) => Some(name),
            _ => None,
        },
        [Parsed::Update(update)] => match &update.table.relation {
            TableFactor::Table { name, .. } => Some(name),
            _ => None,
        },
        [Parsed::Delete(delete)] => match &delete.from {
            FromTable::WithFromKeyword(tables) if tables.len() == 1 => {
                tables.first().and_then(|table| match &table.relation {
                    TableFactor::Table { name, .. } if table.joins.is_empty() => Some(name),
                    _ => None,
                })
            }
            _ => None,
        },
        _ => None,
    }
    .filter(|name| name.0.len() == 1)
    .and_then(|name| name.0.first())
    .and_then(|part| part.as_ident())
    .ok_or_else(|| anyhow!("Unsupported transaction target"))?;
    // Acquire a metadata lock before checking for a transactional table.
    connection
        .execute(
            format!(
                "SELECT * FROM {} WHERE FALSE",
                quote(Engine::Mysql, &table.value)?
            )
            .as_str(),
        )
        .await?;
    ensure!(
        super::mysql_can_inspect_triggers(connection, &table.value).await?,
        "Unsupported transaction target"
    );
    sqlx::query("SELECT 1 FROM information_schema.TABLES t WHERE BINARY t.TABLE_SCHEMA=BINARY DATABASE() AND BINARY t.TABLE_NAME=BINARY ?
        AND t.TABLE_TYPE='BASE TABLE' AND t.ENGINE='InnoDB'
        AND NOT EXISTS (SELECT 1 FROM information_schema.TRIGGERS tr
          WHERE BINARY tr.TRIGGER_SCHEMA=BINARY t.TABLE_SCHEMA AND BINARY tr.EVENT_OBJECT_TABLE=BINARY t.TABLE_NAME)")
        .bind(&table.value).fetch_one(&mut *connection).await?;
    Ok(table.value.clone())
}

impl Driver {
    async fn open(session: &Session, secret: &str, write: bool, manual: bool) -> Result<Self> {
        ensure!(session.target_is_current(), "Database session closed");
        let source = session.source();
        let route = crate::transport::open(source).await?;
        let connection = match source.engine {
            Engine::Sqlite => Connection::Sqlite(open_sqlite(source, write).await?),
            Engine::Postgres => Connection::Postgres(
                open_postgres(&route, secret, &format!("Luma-{}", Uuid::new_v4())).await?,
            ),
            Engine::Mysql | Engine::Mariadb => {
                let mut connection = open_mysql(&route, secret).await?;
                connection
                    .execute(if source.engine == Engine::Mariadb {
                        "SET SESSION max_statement_time=14"
                    } else {
                        "SET SESSION max_execution_time=14000"
                    })
                    .await?;
                Connection::Mysql(connection)
            }
            _ => bail!("SQL dialect unavailable"),
        };
        let mut link = Self {
            connection,
            _endpoint: route,
        };
        link.check_target(session).await?;
        if manual || !write {
            let statement = if source.engine == Engine::Sqlite {
                "BEGIN"
            } else if write {
                "START TRANSACTION"
            } else {
                "START TRANSACTION READ ONLY"
            };
            link.control(statement).await?;
        }
        Ok(link)
    }

    async fn check_target(&mut self, session: &Session) -> Result<()> {
        ensure!(session.active(), "Database session closed");
        if let Connection::Sqlite(connection) = &mut self.connection {
            check_sqlite_target(connection, session).await?;
        }
        Ok(())
    }

    async fn control(&mut self, statement: &'static str) -> Result<()> {
        match &mut self.connection {
            Connection::Sqlite(connection) => {
                connection.lock_handle().await?.remove_progress_handler();
                connection.execute(statement).await?;
            }
            Connection::Postgres(connection) => {
                connection.execute(statement).await?;
            }
            Connection::Mysql(connection) => {
                connection.execute(statement).await?;
            }
        }
        Ok(())
    }

    async fn target(&mut self, console: &SqlConsole) -> Result<Target> {
        Ok(match &mut self.connection {
            Connection::Sqlite(connection) => {
                let cancel = Arc::new(AtomicBool::new(false));
                let weak = Arc::downgrade(&cancel);
                let start = Instant::now();
                connection
                    .lock_handle()
                    .await?
                    .set_progress_handler(1000, move || {
                        start.elapsed() < Duration::from_secs(14)
                            && weak
                                .upgrade()
                                .is_some_and(|token| !token.load(Ordering::Acquire))
                    });
                Target::Sqlite(cancel)
            }
            Connection::Postgres(connection) => {
                let (pid, name, schema) =
                    sqlx::query_as("SELECT pg_backend_pid(), current_setting('application_name'), current_schema()::text")
                        .fetch_one(connection)
                        .await?;
                console.0.schema.send_replace(schema);
                Target::Postgres(pid, name)
            }
            Connection::Mysql(connection) => {
                let id = sqlx::query_scalar("SELECT CONNECTION_ID()")
                    .fetch_one(connection)
                    .await?;
                Target::Mysql(id, format!("/*luma_{}*/", Uuid::new_v4().simple()))
            }
        })
    }

    async fn query(
        &mut self,
        request: &Request,
        target: &Target,
        manual: bool,
        console: &SqlConsole,
    ) -> Result<Page> {
        let Operation::Query(sql) = &request.operation else {
            bail!("A SQL query is required")
        };
        let statement = if let Target::Mysql(_, marker) = target {
            format!("{marker} {sql}")
        } else {
            sql.clone()
        };
        macro_rules! run {
            ($connection:ident,$cell:ident) => {{
                // Cancellation may win while opening a driver or reading table metadata.
                // Polling this future after sending an interrupt must not start a new write.
                request.session.check(request.actor, request.risk)?;
                ensure!(!console.cancelled(), "Query cancelled before execution");
                if request.risk.changes() {
                    let result = sqlx::query(&statement).execute(&mut *$connection).await?;
                    Ok(Page {
                        affected: result.rows_affected(),
                        ..Page::default()
                    })
                } else {
                    let columns = headers($connection.prepare(&statement).await?.columns())?;
                    ensure!(!console.cancelled(), "Query cancelled before execution");
                    let rows = $connection.fetch(statement.as_str());
                    let mut page = collect_page(
                        rows,
                        &request.operation,
                        columns,
                        $cell,
                        crate::MAX_ROWS,
                        !manual && request.risk == Risk::Read,
                    )
                    .await?;
                    if let Some(next) = page.next
                        && request.session.source().query_page(sql, next).is_none()
                    {
                        page.next = None;
                        page.truncated = true;
                    }
                    Ok(page)
                }
            }};
        }
        match &mut self.connection {
            Connection::Sqlite(connection) => {
                check_sqlite_target(connection, &request.session).await?;
                run!(connection, sqlite_cell)
            }
            Connection::Postgres(connection) => run!(connection, postgres_cell),
            Connection::Mysql(connection) => {
                if manual && request.risk.changes() {
                    transactional_mysql(connection, sql).await?;
                }
                run!(connection, mysql_cell)
            }
        }
    }
}

static TRANSACTIONS: Semaphore = Semaphore::const_new(3);
const AUTO: u8 = 0;
const MANUAL: u8 = 1;
const INTERRUPTED: u8 = 2;
const EXPIRED_ROLLED_BACK: u8 = 3;
const CLOSED: &str = "Transaction unavailable. End this session before running another query";
const UNKNOWN: &str = "Transaction outcome unknown. Check the database before retrying";

struct OpenTransaction {
    session: Session,
    id: Uuid,
    path: PathBuf,
    driver: Driver,
    last_used: Instant,
    _permit: SemaphorePermit<'static>,
}

impl OpenTransaction {
    async fn record(&self, status: &'static str) -> Result<()> {
        audit(
            &self.path,
            self.id,
            &self.session,
            Actor::User,
            Some(Risk::Write),
            status,
        )
        .await
        .map_err(|_| anyhow!("Cannot write database audit log"))
    }
}

struct Control {
    transaction: Mutex<Option<OpenTransaction>>,
    state: AtomicU8,
    cancel: watch::Sender<bool>,
    schema: watch::Sender<Option<String>>,
    pending: AtomicBool,
}

#[derive(Clone)]
pub struct SqlConsole(Arc<Control>);

impl Default for SqlConsole {
    fn default() -> Self {
        Self(Arc::new(Control {
            transaction: Mutex::new(None),
            state: AtomicU8::new(AUTO),
            cancel: watch::channel(false).0,
            schema: watch::channel(None).0,
            pending: AtomicBool::new(false),
        }))
    }
}

impl SqlConsole {
    pub fn manual(&self) -> bool {
        self.0.state.load(Ordering::Acquire) != AUTO
    }
    pub fn interrupted(&self) -> bool {
        self.0.state.load(Ordering::Acquire) >= INTERRUPTED
    }
    pub fn rolled_back_on_expiry(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == EXPIRED_ROLLED_BACK
    }
    pub fn pending_changes(&self) -> bool {
        self.manual() && !self.interrupted() && self.0.pending.load(Ordering::Acquire)
    }
    pub fn last_schema(&self) -> Option<String> {
        self.0.schema.borrow().clone()
    }
    pub fn reset_cancel(&self) {
        self.0.cancel.send_replace(false);
    }
    pub fn cancel(&self) {
        self.0.cancel.send_replace(true);
    }
    pub fn cancelled(&self) -> bool {
        *self.0.cancel.borrow()
    }

    pub async fn begin(
        &self,
        session: Session,
        secret: Zeroizing<String>,
        path: PathBuf,
    ) -> Result<()> {
        session.source.validate()?;
        ensure!(
            session.source.engine.is_sql() && session.target_is_current(),
            "Database session closed"
        );
        let mut slot = self
            .0
            .transaction
            .try_lock()
            .map_err(|_| anyhow!("Database console is busy"))?;
        ensure!(slot.is_none() && !self.manual(), "Transaction already open");
        let permit = TRANSACTIONS
            .try_acquire()
            .map_err(|_| anyhow!("Too many active transactions"))?;
        let id = Uuid::new_v4();
        audit(
            &path,
            id,
            &session,
            Actor::User,
            Some(Risk::Metadata),
            "transaction-opening",
        )
        .await
        .map_err(|_| anyhow!("Cannot write database audit log"))?;
        let driver = tokio::time::timeout(
            Duration::from_secs(10),
            Driver::open(
                &session,
                &secret,
                !session.source.read_only && !session.source.production,
                true,
            ),
        )
        .await
        .map_err(|_| anyhow!("Transaction connection timed out"))?
        .map_err(|_| anyhow!("Cannot start database transaction"))?;
        ensure!(session.target_is_current(), "Database session closed");
        let transaction = OpenTransaction {
            session,
            id,
            path,
            driver,
            last_used: Instant::now(),
            _permit: permit,
        };
        transaction.record("transaction-open").await?;
        *slot = Some(transaction);
        self.0.pending.store(false, Ordering::Release);
        self.0.state.store(MANUAL, Ordering::Release);
        // The final console handle can vanish with a pending transaction. Keep
        // the driver alive until this task has attempted rollback and audited it.
        let control = self.0.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Ok(mut slot) = control.transaction.try_lock() else {
                    continue;
                };
                let Some(open) = slot.as_mut().filter(|live| live.id == id) else {
                    return;
                };
                if Arc::strong_count(&control) == 1
                    || !open.session.target_is_current()
                    || open.last_used.elapsed() >= Duration::from_secs(180)
                {
                    control.state.store(INTERRUPTED, Ordering::Release);
                    let confirmed = matches!(
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            open.driver.control("ROLLBACK")
                        )
                        .await,
                        Ok(Ok(()))
                    );
                    let recorded = open
                        .record(if confirmed {
                            "transaction-expired-rolled-back"
                        } else {
                            "transaction-expired-unknown"
                        })
                        .await;
                    if recorded.is_ok() && confirmed {
                        control.state.store(EXPIRED_ROLLED_BACK, Ordering::Release);
                    }
                    slot.take();
                    return;
                }
            }
        });
        Ok(())
    }

    pub async fn finish(&self, commit: bool) -> Result<()> {
        let mut slot = self
            .0
            .transaction
            .try_lock()
            .map_err(|_| anyhow!("Database console is busy"))?;
        if slot.is_none() && !commit {
            let previous = self.0.state.swap(AUTO, Ordering::AcqRel);
            ensure!(previous == EXPIRED_ROLLED_BACK, UNKNOWN);
            return Ok(());
        }
        let open = slot.as_mut().ok_or_else(|| anyhow!(CLOSED))?;
        if commit {
            ensure!(!self.interrupted() && open.session.active(), CLOSED);
        }
        open.record(if commit {
            "commit-requested"
        } else {
            "rollback-requested"
        })
        .await?;
        if commit && open.driver.check_target(&open.session).await.is_err() {
            self.0.state.store(INTERRUPTED, Ordering::Release);
            open.record("commit-target-changed").await?;
            bail!(CLOSED);
        }
        let mut open = slot.take().ok_or_else(|| anyhow!(CLOSED))?;
        let control = self.0.clone();
        tokio::spawn(async move {
            let confirmed = matches!(
                tokio::time::timeout(
                    Duration::from_secs(10),
                    open.driver
                        .control(if commit { "COMMIT" } else { "ROLLBACK" })
                )
                .await,
                Ok(Ok(()))
            );
            let status = if !confirmed {
                "transaction-unknown"
            } else if commit {
                "committed"
            } else {
                "rolled-back"
            };
            let recorded = open.record(status).await;
            control.state.store(AUTO, Ordering::Release);
            recorded.map_err(|_| anyhow!(UNKNOWN))?;
            ensure!(confirmed, UNKNOWN);
            Ok(())
        })
        .await
        .map_err(|_| anyhow!(UNKNOWN))?
    }
}

fn interrupted(error: &anyhow::Error) -> bool {
    if let Some(sqlx::Error::Database(error)) = error.downcast_ref::<sqlx::Error>() {
        matches!(error.code().as_deref(), Some("57014" | "70100" | "9"))
    } else {
        false
    }
}

impl Request {
    pub async fn execute_console(
        self,
        secret: Zeroizing<String>,
        approved: bool,
        console: SqlConsole,
    ) -> Result<Page> {
        if self.actor != Actor::User
            || self.import.is_some()
            || self.schema_change.is_some()
            || !self.session.source.engine.is_sql()
            || !matches!(self.operation, Operation::Query(_))
        {
            self.record("console-denied").await?;
            bail!("Only a user SQL console can use this session");
        }
        if self.risk.changes() && !approved {
            self.record("declined").await?;
            bail!("Change not approved")
        }
        tokio::spawn(self.dispatch_console(secret, console))
            .await
            .map_err(|_| anyhow!("Database operation outcome unknown"))?
    }

    async fn dispatch_console(
        mut self,
        secret: Zeroizing<String>,
        console: SqlConsole,
    ) -> Result<Page> {
        let _permit = CAPACITY
            .try_acquire()
            .map_err(|_| anyhow!("Too many active database requests"))?;
        let mut slot = console
            .0
            .transaction
            .try_lock()
            .map_err(|_| anyhow!("Database console is busy"))?;
        let manual = console.manual();
        if manual {
            if console.interrupted()
                || slot
                    .as_ref()
                    .is_none_or(|open| open.session.id != self.session.id)
            {
                self.record("transaction-unavailable").await?;
                bail!(CLOSED);
            }
            self.transaction = slot.as_ref().map(|open| open.id);
            if self.risk == Risk::Schema {
                self.record("transaction-ddl-denied").await?;
                bail!("End the transaction before running a schema change");
            }
        }
        if console.cancelled() {
            self.record("cancel-before-dispatch").await?;
            bail!("Query cancelled before execution");
        }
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
        let work = async {
            let mut transient;
            let link = if let Some(open) = slot.as_mut() {
                &mut open.driver
            } else {
                transient =
                    Driver::open(&self.session, &secret, self.risk.changes(), false).await?;
                &mut transient
            };
            let target = link.target(&console).await?;
            self.session.check(self.actor, self.risk)?;
            let mut cancel = console.0.cancel.subscribe();
            let query = link.query(&self, &target, manual, &console);
            tokio::pin!(query);
            tokio::select! {
                biased;
                _ = async { cancel.wait_for(|cancelled| *cancelled).await.is_ok() } => {
                    // The driver must acknowledge the interrupt before it is reported as confirmed.
                    let cancellation = tokio::time::timeout(
                        Duration::from_secs(3),
                        target.cancel(&self.session.source, &secret),
                    ).await;
                    if !matches!(cancellation, Ok(Ok(()))) {
                        bail!("Could not confirm cancellation");
                    }
                    query.await
                }
                result = &mut query => result,
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(15), work).await;
        if let Some(open) = slot.as_mut() {
            open.last_used = Instant::now();
            if !matches!(&result, Ok(Ok(_))) {
                console.0.state.store(INTERRUPTED, Ordering::Release);
            } else if self.risk.changes() {
                console.0.pending.store(true, Ordering::Release);
            }
        }
        if console.cancelled() && !matches!(&result, Ok(Ok(_))) {
            let confirmed = matches!(&result,Ok(Err(error)) if interrupted(error));
            self.record(if confirmed {
                "cancel-confirmed"
            } else {
                "cancel-unconfirmed"
            })
            .await?;
            if confirmed {
                bail!("Database confirmed query cancellation")
            }
            bail!("Stopped waiting. The server may still finish this operation.")
        }
        self.finish_result(result).await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::Grant;

    // Two of the three global transaction permits are needed by the interleaving
    // test. Keep the multi-driver exercise from exhausting the remaining permit.
    static TRANSACTION_TESTS: Mutex<()> = Mutex::const_new(());

    #[test]
    fn rejects_client_delimiters_before_dispatching_the_script() {
        for engine in [Engine::Mysql, Engine::Mariadb] {
            assert!(sql_statement_ranges(engine, "SELECT 1;\nDELIMITER //\nSELECT 2//").is_err());
            assert!(sql_statement_ranges(engine, "SELECT 'DELIMITER //'; SELECT 2").is_ok());
            assert!(sql_statement_ranges(engine, "SELECT 1 /*M! ; SELECT 2 */").is_err());
        }
    }

    #[tokio::test]
    async fn transaction_dispatch_and_result_identify_the_owning_console() -> Result<()> {
        let _lock = TRANSACTION_TESTS.lock().await;
        let folder = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(folder.path())?;
        let source = Source {
            id: Uuid::new_v4(),
            name: "transaction fixture".into(),
            engine: Engine::Sqlite,
            route: Default::default(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: file.path().to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        let path = folder.path().join("consoles.log");
        let session = Session::new(source, Grant::None);
        let first = SqlConsole::default();
        let second = SqlConsole::default();
        let secret = Zeroizing::new(String::new());
        first
            .begin(session.clone(), secret.clone(), path.clone())
            .await?;
        second
            .begin(session.clone(), secret.clone(), path.clone())
            .await?;
        for console in [&first, &second] {
            let request = Request::prepare(
                session.clone(),
                Actor::User,
                Operation::Query("SELECT 1234".into()),
                path.clone(),
            )
            .await?;
            let transaction = console
                .0
                .transaction
                .lock()
                .await
                .as_ref()
                .expect("open transaction")
                .id;
            let id = request.id;
            request
                .execute_console(secret.clone(), false, console.clone())
                .await?;
            let log = tokio::fs::read_to_string(&path).await?;
            for status in ["dispatch", "succeeded"] {
                assert!(log.lines().any(|line| line.contains(&id.to_string())
                    && line.contains(&format!("{status}\ttransaction={transaction}"))));
            }
            assert!(!log.contains("SELECT"));
        }
        first.finish(true).await?;
        second.finish(false).await?;
        first
            .begin(session.clone(), secret.clone(), path.clone())
            .await?;
        let pending = Request::prepare(
            session.clone(),
            Actor::User,
            Operation::Query("CREATE TABLE stale_marker(id INTEGER)".into()),
            path.clone(),
        )
        .await?;
        std::fs::rename(file.path(), folder.path().join("original.sqlite"))?;
        std::fs::File::create_new(file.path())?;
        assert!(
            pending
                .execute_console(secret.clone(), true, second.clone())
                .await
                .is_err()
        );
        assert!(first.finish(true).await.is_err());
        first.finish(false).await?;
        assert!(second.begin(session, secret, path).await.is_err());
        assert_eq!(std::fs::metadata(file.path())?.len(), 0);
        assert_eq!(
            std::fs::metadata(folder.path().join("original.sqlite"))?.len(),
            0
        );
        Ok(())
    }

    #[test]
    fn script_boundaries_preserve_utf8_and_quoted_semicolons() -> Result<()> {
        let script = "  SELECT '你好;🌐';\r\nSELECT 2; ; ";
        let ranges = sql_statement_ranges(Engine::Postgres, script)?;
        let statements = ranges
            .iter()
            .filter_map(|range| script.get(range.clone()))
            .collect::<Vec<_>>();
        assert_eq!(statements, ["SELECT '你好;🌐'", "SELECT 2"]);
        assert!(sql_statement_ranges(Engine::Sqlite, &"SELECT 1;".repeat(17)).is_err());
        assert!(sql_statement_ranges(Engine::Mysql, "SELECT 1; SELECT 'incomplete").is_err());
        assert!(sql_statement_ranges(Engine::Mysql, "SELECT 1 /*! ; SELECT 2 */").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn releasing_console_rolls_back_and_records_abandonment() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(folder.path())?;
        let source = Source {
            id: Uuid::new_v4(),
            name: "transaction fixture".into(),
            engine: Engine::Sqlite,
            route: Default::default(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: file.path().to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        super::super::execute(
            &source,
            "",
            &Operation::Query("CREATE TABLE items (id INTEGER PRIMARY KEY)".into()),
            Risk::Schema,
        )
        .await?;
        let path = folder.path().join("expired.log");
        let session = Session::new(source.clone(), Grant::None);
        let console = SqlConsole::default();
        console
            .begin(session.clone(), Zeroizing::new(String::new()), path.clone())
            .await?;
        Request::prepare(
            session,
            Actor::User,
            Operation::Query("INSERT INTO items VALUES (1)".into()),
            path.clone(),
        )
        .await?
        .execute_console(Zeroizing::new(String::new()), true, console.clone())
        .await?;
        drop(console);
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if tokio::fs::read_to_string(&path)
                    .await?
                    .contains("transaction-expired-rolled-back")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let page = super::super::execute(
            &source,
            "",
            &Operation::Query("SELECT * FROM items".into()),
            Risk::Read,
        )
        .await?;
        assert!(page.rows.is_empty());
        Ok(())
    }

    pub(crate) async fn exercise(source: &Source, secret: &str) -> Result<()> {
        let _lock = TRANSACTION_TESTS.lock().await;
        let folder = tempfile::tempdir()?;
        let audit = folder.path().join("audit.log");
        let session = Session::new(source.clone(), Grant::Data);
        let controller = SqlConsole::default();
        let password = Zeroizing::new(secret.to_owned());
        let run = |sql: String, approved: bool| {
            let console = controller.clone();
            let session = session.clone();
            let password = password.clone();
            let audit = audit.clone();
            async move {
                Request::prepare(session, Actor::User, Operation::Query(sql), audit)
                    .await?
                    .execute_console(password, approved, console)
                    .await
            }
        };
        let table = format!("tx_{}", source.id.simple());
        let read = format!("SELECT COUNT(*) FROM {table}");
        let insert = format!("INSERT INTO {table} (id) VALUES (1)");
        run(
            format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY)"),
            true,
        )
        .await?;
        controller
            .begin(session.clone(), password.clone(), audit.clone())
            .await?;
        controller.cancel();
        assert!(run(insert.clone(), true).await.is_err());
        controller.reset_cancel();
        assert!(
            tokio::fs::read_to_string(&audit)
                .await?
                .contains("cancel-before-dispatch")
        );
        assert!(run(insert.clone(), false).await.is_err());
        assert!(run(format!("DROP TABLE {table}"), true).await.is_err());
        assert_eq!(run(insert.clone(), true).await?.affected, 1);
        assert!(controller.pending_changes());
        assert_eq!(
            run(read.clone(), false).await?.rows,
            vec![vec![Some("1".into())]]
        );
        let outside = Operation::Query(read.clone());
        assert_eq!(
            super::super::execute(source, secret, &outside, Risk::Read)
                .await?
                .rows,
            vec![vec![Some("0".into())]]
        );
        let agent = Actor::Agent {
            thread: 1,
            call: Uuid::new_v4(),
        };
        let forbidden =
            Request::prepare(session.clone(), agent, outside.clone(), audit.clone()).await?;
        assert!(
            forbidden
                .execute_console(password.clone(), true, controller.clone())
                .await
                .is_err()
        );
        controller.finish(false).await?;
        assert!(!controller.pending_changes());
        assert_eq!(
            run(read.clone(), false).await?.rows,
            vec![vec![Some("0".into())]]
        );
        controller
            .begin(session.clone(), password.clone(), audit.clone())
            .await?;
        run(insert.clone(), true).await?;
        controller.finish(true).await?;
        assert_eq!(
            run(read.clone(), false).await?.rows,
            vec![vec![Some("1".into())]]
        );

        // Keep the fixture tiny; the cross product lets us interrupt a streaming
        // aggregate without granting the console access to sleep or admin calls.
        let values = (2..=96)
            .map(|id| format!("({id})"))
            .collect::<Vec<_>>()
            .join(",");
        run(format!("INSERT INTO {table} VALUES {values}"), true).await?;
        controller
            .begin(session.clone(), password.clone(), audit.clone())
            .await?;
        let slow = run(
            format!(
                "SELECT SUM(a.id + b.id + c.id + d.id + e.id) FROM {table} a CROSS JOIN {table} b CROSS JOIN {table} c CROSS JOIN {table} d CROSS JOIN {table} e"
            ),
            false,
        );
        let stop = async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            controller.cancel();
        };
        let (result, ()) = tokio::join!(slow, stop);
        let cancelled = result.expect_err("The aggregate should have been interrupted");
        assert_eq!(
            cancelled.to_string(),
            "Database confirmed query cancellation",
            "{:?}",
            source.engine
        );
        assert!(controller.interrupted());
        assert!(controller.finish(true).await.is_err());
        controller.finish(false).await?;
        controller.reset_cancel();
        assert_eq!(
            run(read.clone(), false).await?.rows,
            vec![vec![Some("96".into())]]
        );
        controller
            .begin(session.clone(), password.clone(), audit.clone())
            .await?;
        run(format!("DELETE FROM {table} WHERE id=1"), true).await?;
        session.close();
        assert!(controller.finish(true).await.is_err());
        controller.finish(false).await?;
        assert_eq!(
            super::super::execute(source, secret, &outside, Risk::Read)
                .await?
                .rows,
            vec![vec![Some("96".into())]]
        );
        let log = tokio::fs::read_to_string(audit).await?;
        for expected in ["declined", "committed", "rolled-back", "cancel-confirmed"] {
            assert!(log.contains(expected), "{expected}");
        }
        assert!(!log.contains(&table));
        super::super::execute(
            source,
            secret,
            &Operation::Query(format!("DROP TABLE {table}")),
            Risk::Schema,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn routines(source: &Source, secret: &str) -> Result<()> {
        let name = format!("inspect_{}", source.id.simple());
        let caller = format!("caller_{}", source.id.simple());
        if source.engine == Engine::Postgres {
            let route = crate::transport::open(source).await?;
            let mut connection = open_postgres(&route, secret, "Luma test").await?;
            for datatype in ["integer", "text"] {
                connection.execute(format!("CREATE FUNCTION {name}(input {datatype}) RETURNS {datatype} LANGUAGE sql AS $$SELECT input$$").as_str()).await?;
            }
            connection.execute(format!("CREATE FUNCTION {caller}() RETURNS integer LANGUAGE sql AS $$SELECT {name}(42)$$").as_str()).await?;
        } else {
            let route = crate::transport::open(source).await?;
            let mut connection = open_mysql(&route, secret).await?;
            connection
                .execute(format!("CREATE PROCEDURE {name}() SELECT 123 AS test_column").as_str())
                .await?;
            connection
                .execute(format!("CREATE PROCEDURE {caller}() CALL {name}()").as_str())
                .await?;
        }
        let references = super::super::execute(
            source,
            secret,
            &Operation::RoutineUses(name.clone()),
            Risk::Metadata,
        )
        .await?;
        assert!(references.rows.iter().any(|row| {
            row.first().and_then(Option::as_ref) == Some(&caller)
                && row
                    .get(2)
                    .and_then(Option::as_deref)
                    .is_some_and(|text| text.contains(&name))
        }));
        let catalog =
            super::super::execute(source, secret, &Operation::Routines, Risk::Metadata).await?;
        assert!(
            catalog
                .rows
                .iter()
                .any(|row| row.first().and_then(Option::as_ref) == Some(&name))
        );
        let detail = super::super::execute(
            source,
            secret,
            &Operation::Routine(name.clone()),
            Risk::Metadata,
        )
        .await?;
        assert_eq!(
            detail.rows.len(),
            if source.engine == Engine::Postgres {
                2
            } else {
                1
            }
        );
        assert!(detail.rows.iter().all(|row| {
            row.get(2)
                .and_then(Option::as_deref)
                .is_some_and(|body| body.contains("SELECT"))
        }));
        if source.engine == Engine::Postgres {
            let route = crate::transport::open(source).await?;
            let mut connection = open_postgres(&route, secret, "Luma test").await?;
            connection
                .execute(format!("DROP FUNCTION {caller}()").as_str())
                .await?;
            for datatype in ["integer", "text"] {
                connection
                    .execute(format!("DROP FUNCTION {name}({datatype})").as_str())
                    .await?;
            }
        } else {
            let route = crate::transport::open(source).await?;
            let mut connection = open_mysql(&route, secret).await?;
            connection
                .execute(format!("DROP PROCEDURE {caller}").as_str())
                .await?;
            connection
                .execute(format!("DROP PROCEDURE {name}").as_str())
                .await?;
        }
        Ok(())
    }
}
