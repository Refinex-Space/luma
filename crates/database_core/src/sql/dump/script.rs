use super::{DEADLINE, Job, Progress, Rejected, open_mysql, verify_target};
use crate::{Actor, CAPACITY, Engine, MAX_CELL, Operation, Risk, Session};
use anyhow::{Result, anyhow, bail, ensure};
use regex::Regex;
use sha2::{Digest, Sha256};
use sqlparser::{
    ast::{AssignmentTarget, Statement as Parsed},
    dialect::MySqlDialect,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};
use sqlx::{Connection as _, Executor as _, MySqlConnection, Row as _};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, atomic::Ordering},
    time::Duration,
};
use tokio::io::AsyncReadExt as _;
use zeroize::Zeroizing;

pub(super) const LIMIT: u64 = 64 * 1024 * 1024;
pub(super) const MAX_STATEMENTS: usize = 250_000;
const FILE: &str = "Choose a UTF-8 SQL file up to 64 MiB";
const INVALID: &str = "Use supported SQL without database qualifiers, escapes or DROP";
const COMMENT: &str =
    "Use ordinary SQL comments only. Executable comments, hints and nested comments are blocked.";
const TARGET: &str =
    "SQL file writes require an InnoDB base table without triggers and permission to inspect them";
const CASCADE: &str =
    "Cannot rule out cascading changes to other rows. This statement was not run.";
const FAILED: &str = "SQL statement failed or timed out. Verify its outcome before retrying.";
const CONNECTION: &str = "Cannot connect to the selected database";

// SHOW CREATE TABLE emits engine, counter and collation options. Accept only that
// exact suffix. Do not relax the console's ban on arbitrary table options.
static SUFFIX: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"(?i-u)\A ENGINE=InnoDB( AUTO_INCREMENT=[0-9]{1,20})? DEFAULT CHARSET=[a-z0-9_]{1,64}( COLLATE=[a-z0-9_]{1,64})?\z",
    )
});

fn policy_sql(sql: &str) -> Result<&str> {
    ensure!(sql.len() <= MAX_CELL && !sql.contains([';', '\0', '\\', '#', '@'])
        && !sql.contains("--") && !sql.contains("/*") && !sql.contains("*/")
        && !sql.chars().any(|character| matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}' | '\u{feff}')), INVALID);
    let tokens = Tokenizer::new(&MySqlDialect {}, sql)
        .tokenize()
        .map_err(|_| anyhow!(INVALID))?;
    for token in &tokens {
        match token {
            Token::Period => bail!(INVALID),
            Token::Word(word)
                if word.quote_style.is_none()
                    && matches!(
                        word.value.to_ascii_uppercase().as_str(),
                        "DROP"
                            | "IGNORE"
                            | "TRUNCATE"
                            | "OUTFILE"
                            | "DUMPFILE"
                            | "DIRECTORY"
                            | "TABLESPACE"
                    ) =>
            {
                bail!(INVALID)
            }
            _ => {}
        }
    }
    if sql
        .get(..13)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CREATE TABLE "))
        && let Some((definition, suffix)) = sql.rsplit_once(')')
        && SUFFIX
            .as_ref()
            .is_ok_and(|pattern| pattern.is_match(suffix))
    {
        return sql.get(..=definition.len()).ok_or_else(|| anyhow!(INVALID));
    }
    Ok(sql)
}

pub(super) fn classify(engine: Engine, sql: &str) -> Result<Risk> {
    super::super::policy::classify(engine, policy_sql(sql)?)
}

#[derive(Debug)]
pub struct StatementError {
    pub number: usize,
    pub reason: String,
}

impl std::fmt::Display for StatementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Statement {} · {}", self.number, self.reason)
    }
}

impl std::error::Error for StatementError {}

struct Statement {
    range: Range<usize>,
    risk: Risk,
}

pub struct Script {
    job: Job,
    text: String,
    statements: Vec<Statement>,
    risk: Risk,
    fingerprint: String,
}

async fn read(path: &Path) -> Result<String> {
    let metadata = tokio::fs::metadata(path).await?;
    ensure!(metadata.is_file() && metadata.len() <= LIMIT, FILE);
    let mut text = String::new();
    tokio::fs::File::open(path)
        .await?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .await?;
    ensure!(text.len() as u64 <= LIMIT, FILE);
    Ok(text)
}

fn without_comments(text: String) -> Result<String> {
    if !text.contains('#') && !text.contains("--") && !text.contains("/*") {
        return Ok(text);
    }
    let mut clean = String::with_capacity(text.len());
    let mut input = text.chars().peekable();
    while let Some(character) = input.next() {
        match character {
            '\'' | '"' | '`' => {
                clean.push(character);
                loop {
                    let current = input.next().ok_or_else(|| anyhow!(INVALID))?;
                    ensure!(current != '\\', INVALID);
                    clean.push(current);
                    if current == character {
                        if input.next_if_eq(&character).is_none() {
                            break;
                        }
                        clean.push(character);
                    }
                }
            }
            '/' if input.next_if_eq(&'*').is_some() => {
                let mut prefix = input.clone();
                let first = prefix.find(|character| !character.is_ascii_whitespace());
                ensure!(
                    !matches!(first, Some('!' | '+'))
                        && !(matches!(first, Some('M' | 'm' | 'T' | 't'))
                            && prefix.next() == Some('!')),
                    COMMENT
                );
                loop {
                    let current = input.next().ok_or_else(|| anyhow!(COMMENT))?;
                    if current == '*' && input.next_if_eq(&'/').is_some() {
                        break;
                    }
                    ensure!(current != '/' || input.peek() != Some(&'*'), COMMENT);
                }
                // Preserve a token boundary even for comments embedded within a line.
                clean.push(' ');
            }
            '#' | '-' if character == '#' || input.next_if_eq(&'-').is_some() => {
                ensure!(
                    character == '#' || input.peek().is_some_and(char::is_ascii_whitespace),
                    COMMENT
                );
                for current in input.by_ref() {
                    if current == '\n' {
                        break;
                    }
                }
                clean.push('\n');
            }
            _ => clean.push(character),
        }
    }
    Ok(clean)
}

fn parse(session: &Session, text: &str) -> Result<(Vec<Statement>, Risk)> {
    let mut statements = Vec::new();
    let mut highest = Risk::Read;
    let mut offset = text
        .strip_prefix('\u{feff}')
        .map_or(0, |_| '\u{feff}'.len_utf8());
    let body = text.get(offset..).ok_or_else(|| anyhow!(FILE))?;
    for fragment in body.split_inclusive(';') {
        let start = offset;
        offset += fragment.len();
        let fragment = fragment.strip_suffix(';').unwrap_or(fragment);
        let statement = fragment.trim();
        if statement.is_empty() {
            continue;
        }
        ensure!(
            statements.len() < MAX_STATEMENTS,
            "Run at most 250,000 SQL statements per file"
        );
        session.check(Actor::User, Risk::Read)?;
        let risk = policy_sql(statement)
            .and_then(|sql| session.source().risk(&Operation::Query(sql.to_owned())))
            .map_err(|error| StatementError {
                number: statements.len() + 1,
                reason: error.to_string(),
            })?;
        if risk == Risk::Schema || highest == Risk::Read {
            highest = risk;
        }
        let start = start + fragment.len() - fragment.trim_start().len();
        statements.push(Statement {
            range: start..start + statement.len(),
            risk,
        });
    }
    ensure!(!statements.is_empty(), "Enter a query");
    Ok((statements, highest))
}

impl Script {
    pub async fn prepare(session: Session, path: PathBuf, audit: PathBuf) -> Result<Self> {
        let job = Job::new(session, audit)?;
        let result = async {
            let text = read(&path).await.map_err(|_| anyhow!(FILE))?;
            let session = job.session.clone();
            let (text, statements, risk) = tokio::task::spawn_blocking(move || -> Result<_> {
                let text = without_comments(text)?;
                let (statements, risk) = parse(&session, &text)?;
                Ok((text, statements, risk))
            })
            .await
            .map_err(|_| anyhow!(INVALID))??;
            job.session.check(Actor::User, risk)?;
            Ok::<_, anyhow::Error>((text, statements, risk))
        }
        .await;
        let (text, statements, risk) = match result {
            Ok(parsed) => parsed,
            Err(error) => {
                job.record(None, "sql-file-denied").await?;
                return Err(error);
            }
        };
        let first = statements.first().ok_or_else(|| anyhow!(INVALID))?;
        let last = statements.last().ok_or_else(|| anyhow!(INVALID))?;
        let preview = text
            .get(first.range.start..last.range.end)
            .ok_or_else(|| anyhow!(INVALID))?;
        let hash = format!("{:x}", Sha256::digest(preview.as_bytes()));
        let fingerprint = format!("{:.16}-{:.16}-{}", job.target(None), hash, statements.len());
        let script = Self {
            job,
            text,
            statements,
            risk,
            fingerprint,
        };
        script.record(risk, "requested").await?;
        Ok(script)
    }

    async fn record(&self, risk: Risk, stage: &str) -> Result<()> {
        // Rotation can discard the approval while a large script is still running.
        self.job
            .record(
                Some(risk),
                &format!("sql-file-{stage}-{}", self.fingerprint),
            )
            .await
    }

    pub fn risk(&self) -> Risk {
        self.risk
    }

    pub fn count(&self, risk: Risk) -> usize {
        self.statements
            .iter()
            .filter(|statement| statement.risk == risk)
            .count()
    }

    pub fn statement_count(&self) -> usize {
        self.statements.len()
    }

    pub fn preview(&self, range: Range<usize>) -> Option<&str> {
        let statements = self.statements.get(range)?;
        self.text
            .get(statements.first()?.range.start..statements.last()?.range.end)
    }

    pub async fn execute(
        self,
        secret: Zeroizing<String>,
        approved: bool,
        progress: Arc<Progress>,
    ) -> Result<()> {
        if !approved {
            self.record(self.risk, "declined").await?;
            bail!("Change not approved");
        }
        // Keep the final audit even if the UI closes during an autocommit statement.
        tokio::spawn(async move {
            let result = self.run(&secret, &progress).await;
            let status = if result.is_ok() {
                "complete"
            } else {
                "stopped"
            };
            self.record(self.risk, &format!("{status}-{}", progress.completed()))
                .await?;
            result
        })
        .await
        .map_err(|_| anyhow!(FAILED))?
    }

    async fn run(&self, secret: &str, progress: &Progress) -> Result<()> {
        let _permit = CAPACITY
            .try_acquire()
            .map_err(|_| anyhow!("Too many active database requests"))?;
        progress.check(&self.job.session)?;
        self.record(self.risk, "approved-dispatch").await?;
        let (_endpoint, mut connection) = tokio::time::timeout(Duration::from_secs(15), async {
            let endpoint = crate::transport::open(self.job.session.source()).await?;
            let mut connection = open_mysql(&endpoint, secret).await?;
            verify_target(&mut connection, self.job.session.source()).await?;
            // Never weaken the server's write checks for a user script.
            connection.execute(
                "SET SESSION time_zone='+00:00', sql_mode=CONCAT_WS(',', NULLIF(@@SESSION.sql_mode,''),
                    'STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION,NO_AUTO_VALUE_ON_ZERO')"
            ).await?;
            Ok::<_, anyhow::Error>((endpoint, connection))
        })
        .await
        .map_err(|_| anyhow!(CONNECTION))?
        .map_err(|error|anyhow!(error.downcast_ref::<Rejected>().map_or(CONNECTION,|reason|reason.0)))?;
        let started = tokio::time::Instant::now();
        for (index, statement) in self.statements.iter().enumerate() {
            ensure!(started.elapsed() < DEADLINE, "SQL file timed out");
            progress.check(&self.job.session)?;
            let sql = self
                .text
                .get(statement.range.clone())
                .ok_or_else(|| anyhow!(INVALID))?;
            let risk = statement.risk;
            self.record(risk, &format!("dispatch-{}", index + 1))
                .await?;
            progress.check(&self.job.session)?;
            let result = tokio::time::timeout(
                Duration::from_secs(15),
                execute(&mut connection, sql, risk, &self.job.session, progress),
            )
            .await;
            let failure = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(
                    error
                        .downcast_ref::<Rejected>()
                        .map_or(FAILED, |reason| reason.0),
                ),
                Err(_) => Some(FAILED),
            };
            if let Some(reason) = failure {
                bail!(StatementError {
                    number: index + 1,
                    reason: reason.to_owned()
                });
            }
            progress.completed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

async fn no_cascade(connection: &mut MySqlConnection, table: &str, sql: &str) -> Result<bool> {
    if sql
        .split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("INSERT"))
    {
        return Ok(true);
    }
    let statements = Parser::new(&MySqlDialect {})
        .with_recursion_limit(32)
        .try_with_sql(sql)?
        .parse_statements()?;
    let rule = match statements.as_slice() {
        [Parsed::Update(update)] => {
            // InnoDB requires an index on every referenced key. Updating ordinary
            // non-indexed columns cannot cascade, even with invisible child tables.
            let rows = sqlx::query(
                "SELECT c.COLUMN_NAME FROM information_schema.COLUMNS c
                 WHERE BINARY c.TABLE_SCHEMA=BINARY DATABASE() AND BINARY c.TABLE_NAME=BINARY ?
                 AND NOT EXISTS (SELECT 1 FROM information_schema.STATISTICS s
                    WHERE BINARY s.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY s.TABLE_NAME=BINARY c.TABLE_NAME
                    AND s.COLUMN_NAME=c.COLUMN_NAME)
                 AND NOT EXISTS (SELECT 1 FROM information_schema.COLUMNS other
                    WHERE BINARY other.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY other.TABLE_NAME=BINARY c.TABLE_NAME
                    AND (COALESCE(other.GENERATION_EXPRESSION,'')<>'' OR LOWER(other.EXTRA) LIKE '%on update%'))"
            ).bind(table).fetch_all(&mut *connection).await?;
            if update.assignments.iter().all(|assignment| {
                let AssignmentTarget::ColumnName(name) = &assignment.target else {
                    return false;
                };
                let [part] = name.0.as_slice() else {
                    return false;
                };
                let Some(column) = part.as_ident() else {
                    return false;
                };
                rows.iter().any(|row| {
                    row.try_get_unchecked::<&str, _>(0)
                        .is_ok_and(|name| name == column.value)
                })
            }) {
                return Ok(true);
            }
            "UPDATE_RULE"
        }
        [Parsed::Delete(_)] => "DELETE_RULE",
        _ => return Ok(false),
    };
    // A schema-scoped account cannot see references from inaccessible schemas.
    let global = sqlx::query(
        "SELECT 1 FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE='SELECT'
         AND BINARY GRANTEE=BINARY CONCAT(QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))"
    ).fetch_optional(&mut *connection).await?;
    if global.is_none() {
        return Ok(false);
    }
    if let Some(row) = connection
        .fetch_optional("SHOW GLOBAL VARIABLES LIKE 'partial_revokes'")
        .await?
        && !row
            .try_get_unchecked::<&str, _>(1)?
            .eq_ignore_ascii_case("OFF")
    {
        return Ok(false);
    }
    // MariaDB 11.4 can report a NULL parent in REFERENTIAL_CONSTRAINTS.
    // Locate incoming keys independently and reject any key without a known rule.
    let check = format!(
        "SELECT 1 FROM information_schema.KEY_COLUMN_USAGE k
         LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS r
           ON BINARY r.CONSTRAINT_SCHEMA=BINARY k.CONSTRAINT_SCHEMA
          AND BINARY r.TABLE_NAME=BINARY k.TABLE_NAME
          AND BINARY r.CONSTRAINT_NAME=BINARY k.CONSTRAINT_NAME
         WHERE k.REFERENCED_TABLE_SCHEMA=DATABASE() AND k.REFERENCED_TABLE_NAME=?
           AND COALESCE(r.{rule},'') NOT IN ('RESTRICT','NO ACTION') LIMIT 1"
    );
    Ok(sqlx::query(&check)
        .bind(table)
        .fetch_optional(&mut *connection)
        .await?
        .is_none())
}

async fn execute(
    connection: &mut MySqlConnection,
    sql: &str,
    risk: Risk,
    session: &Session,
    progress: &Progress,
) -> Result<()> {
    if risk == Risk::Write {
        let mut transaction = connection.begin().await?;
        let table = super::super::console::transactional_mysql(&mut transaction, sql)
            .await
            .map_err(|_| Rejected(TARGET))?;
        ensure!(
            no_cascade(&mut transaction, &table, sql)
                .await
                .map_err(|_| Rejected(CASCADE))?,
            Rejected(CASCADE)
        );
        progress.check(session)?;
        sqlx::query(sql)
            .persistent(false)
            .execute(&mut *transaction)
            .await?;
        progress.check(session)?;
        transaction.commit().await?;
        return Ok(());
    }
    if !risk.changes() {
        connection.execute("START TRANSACTION READ ONLY").await?;
    }
    progress.check(session)?;
    sqlx::query(sql)
        .persistent(false)
        .execute(&mut *connection)
        .await?;
    if !risk.changes() {
        connection.execute("ROLLBACK").await?;
    }
    Ok(())
}
