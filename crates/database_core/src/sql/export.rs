use super::{headers, is_binary, is_numeric, open_mysql, open_postgres, open_sqlite, table_view};
use crate::{Actor, CAPACITY, Engine, Operation, Page, Request, Risk, Session};
use anyhow::{Result, anyhow, bail, ensure};
use futures::{SinkExt as _, TryStreamExt as _, channel::mpsc, stream::BoxStream};
use sha2::{Digest, Sha256};
use sqlx::{Column as _, Executor as _, Row, Statement as _, TypeInfo as _, ValueRef as _};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;

pub(crate) const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const BATCH_BYTES: usize = 256 * 1024;
pub(crate) const BATCH_ROWS: usize = 128;
const DEADLINE: Duration = Duration::from_secs(900);

#[derive(Debug)]
pub(crate) struct Rejected(pub(crate) &'static str);

impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for Rejected {}

#[must_use]
pub struct ExportReceipt {
    request: Request,
    count: u64,
}

impl ExportReceipt {
    pub fn rows(&self) -> u64 {
        self.count
    }

    pub async fn finish(self, published: bool) -> Result<()> {
        if published {
            self.request
                .record(&format!("export-published-{}", self.count))
                .await
        } else {
            self.request.record("export-discarded").await
        }
    }
}

struct Stream {
    session: Session,
    cancel: Arc<AtomicBool>,
    expected: Vec<String>,
    output: mpsc::Sender<Page>,
}

impl Stream {
    fn check(&self) -> Result<()> {
        ensure!(self.session.active(), Rejected("Database session closed"));
        ensure!(
            !self.cancel.load(Ordering::Acquire),
            Rejected("Export cancelled")
        );
        Ok(())
    }

    async fn read<R: Row>(
        &mut self,
        mut rows: BoxStream<'_, sqlx::Result<R>>,
        text: fn(&R, usize) -> Result<String>,
    ) -> Result<u64>
    where
        usize: sqlx::ColumnIndex<R>,
    {
        let mut count = 0;
        let mut bytes = 0;
        let mut batch = Page::default();
        while let Some(row) = rows.try_next().await? {
            self.check()?;
            ensure!(
                row.columns()
                    .iter()
                    .map(|column| column.name())
                    .eq(self.expected.iter().map(String::as_str)),
                Rejected("Result columns changed. Run the query again.")
            );
            let mut values = Vec::with_capacity(row.len());
            let mut numeric = Vec::with_capacity(row.len());
            let mut size = 0;
            for index in 0..row.len() {
                let raw = row.try_get_raw(index)?;
                if raw.is_null() {
                    numeric.push(false);
                    values.push(None);
                    continue;
                }
                let kind = raw.type_info();
                ensure!(
                    !is_binary(kind.name()),
                    Rejected("Binary previews cannot be exported")
                );
                let value = text(&row, index)?;
                size += value.len() + size_of::<Option<String>>();
                ensure!(size <= MAX_ROW_BYTES, Rejected("Export row exceeds 8 MiB"));
                numeric.push(is_numeric(kind.name()));
                values.push(Some(value));
            }
            bytes += size;
            count += 1;
            batch.binary_cells.push(vec![false; values.len()]);
            batch.rows.push(values);
            batch.numeric_cells.push(numeric);
            if bytes >= BATCH_BYTES || batch.rows.len() >= BATCH_ROWS {
                self.send(std::mem::take(&mut batch)).await?;
                bytes = 0;
            }
        }
        if !batch.rows.is_empty() {
            self.send(batch).await?;
        }
        self.check()?;
        Ok(count)
    }

    async fn send(&mut self, mut batch: Page) -> Result<()> {
        batch.columns = self.expected.clone();
        self.output
            .send(batch)
            .await
            .map_err(|_| Rejected("Export writer stopped"))?;
        Ok(())
    }

    async fn run(
        &mut self,
        operation: &Operation,
        secret: &str,
        origin: Option<&table_view::Origin>,
    ) -> Result<u64> {
        self.check()?;
        let endpoint = crate::transport::open(self.session.source()).await?;
        self.check()?;
        macro_rules! read {
            ($connection:ident, $driver:ident, $decode:expr) => {{
                self.check()?;
                let plan = if let Some(origin) = origin {
                    let plan = table_view::Plan::$driver(
                        &mut $connection, endpoint.source.engine, &origin.object, &origin.view,
                    ).await?;
                    origin.check_schema(&plan)?;
                    Some(plan)
                } else {
                    None
                };
                let statement = match (operation, &plan) {
                    (Operation::Query(sql), None) => sql.as_str(),
                    (Operation::Browse { .. }, Some(plan)) => plan.sql.as_str(),
                    _ => bail!(table_view::CHANGED),
                };
                let columns = headers($connection.prepare(statement).await?.columns())?;
                ensure!(
                    columns == self.expected,
                    Rejected("Result columns changed. Run the query again.")
                );
                self.check()?;
                // Fetch in text protocol so DECIMAL, date/time and JSON values keep their precision.
                let rows = if let Some(plan) = &plan {
                    table_view::fetch!($connection, plan)
                } else {
                    $connection.fetch(statement)
                };
                self.read(rows, $decode).await
            }};
        }
        match endpoint.source.engine {
            Engine::Sqlite => {
                let mut connection = open_sqlite(&endpoint.source, false).await?;
                super::check_sqlite_target(&mut connection, &self.session).await?;
                let alive = Arc::downgrade(&self.cancel);
                let session = self.session.clone();
                connection
                    .lock_handle()
                    .await?
                    .set_progress_handler(1000, move || {
                        session.active()
                            && alive
                                .upgrade()
                                .is_some_and(|cancel| !cancel.load(Ordering::Acquire))
                    });
                connection.execute("BEGIN").await?;
                read!(connection, sqlite, |row, index| {
                    let raw = row.try_get_raw(index)?;
                    match raw.type_info().name() {
                        "INTEGER" => Ok(row.try_get::<i64, _>(index)?.to_string()),
                        "REAL" => Ok(format!("{:?}", row.try_get::<f64, _>(index)?)),
                        _ => utf8(row.try_get_unchecked::<&[u8], _>(index)?),
                    }
                })
            }
            Engine::Postgres => {
                let mut connection = open_postgres(&endpoint, secret, "Luma export").await?;
                connection.execute("BEGIN READ ONLY").await?;
                connection
                    .execute("SET LOCAL statement_timeout = 900000")
                    .await?;
                read!(connection, postgres, |row, index| utf8(
                    row.try_get_raw(index)?
                        .as_bytes()
                        .map_err(sqlx::Error::Decode)?
                ))
            }
            Engine::Mysql | Engine::Mariadb => {
                let mut connection = open_mysql(&endpoint, secret).await?;
                connection
                    .execute(if endpoint.source.engine == Engine::Mariadb {
                        "SET SESSION max_statement_time = 900"
                    } else {
                        "SET SESSION max_execution_time = 900000"
                    })
                    .await?;
                connection.execute("START TRANSACTION READ ONLY").await?;
                read!(connection, mysql, |row, index| utf8(
                    row.try_get_unchecked::<&[u8], _>(index)?
                ))
            }
            _ => bail!(Rejected("Only read-only results can be exported in full")),
        }
    }
}

fn utf8(bytes: &[u8]) -> Result<String> {
    ensure!(
        bytes.len() <= MAX_ROW_BYTES,
        Rejected("Export row exceeds 8 MiB")
    );
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| Rejected("Binary previews cannot be exported"))?
        .to_owned())
}

impl Page {
    pub fn export_columns(&self, engine: Engine) -> Vec<String> {
        let mut columns = self.columns.clone();
        // The ES grid header includes timing and hit metadata specific to the preview.
        if engine == Engine::Elasticsearch
            && let Some(label) = columns.get_mut(3)
            && label.starts_with("_source · ")
        {
            *label = "_source".into();
        }
        columns
    }
}

impl Request {
    async fn transfer(
        &self,
        secret: &str,
        original: &Page,
        cancel: Arc<AtomicBool>,
        mut output: mpsc::Sender<Page>,
    ) -> Result<u64> {
        let source = self.session.source();
        let expected = original.export_columns(source.engine);
        match source.engine {
            Engine::Elasticsearch => {
                crate::elastic::stream_export(self, secret, &expected, &cancel, &mut output).await
            }
            Engine::Redis => {
                let original_type = original.redis_type.as_deref().ok_or(Rejected(
                    "Redis key changed or could not be read completely",
                ))?;
                crate::redis_driver::stream_export(
                    &self.session,
                    secret,
                    &self.operation,
                    &expected,
                    original_type,
                    &cancel,
                    &mut output,
                )
                .await
            }
            _ => {
                let mut stream = Stream {
                    session: self.session.clone(),
                    cancel: cancel.clone(),
                    expected,
                    output,
                };
                stream
                    .run(&self.operation, secret, original.table_origin.as_ref())
                    .await
            }
        }
    }

    pub async fn stream_export(
        self,
        secret: Zeroizing<String>,
        original: &Page,
        cancel: Arc<AtomicBool>,
        output: mpsc::Sender<Page>,
    ) -> Result<ExportReceipt> {
        let source = self.session.source();
        if let Err(error) = table_view::Origin::check(&self.session, &self.operation, original) {
            self.record("export-denied").await?;
            return Err(error);
        }
        if self.actor != Actor::User
            || self.risk != Risk::Read
            || (source.engine == Engine::Redis
                && !matches!(self.operation, Operation::Browse { .. }))
            || original.routine.is_some()
            || original.routine_output.is_some()
            || !original.routine_signatures.is_empty()
            || !matches!(
                self.operation,
                Operation::Query(_) | Operation::Browse { .. }
            )
            || original.columns.is_empty()
            || original.columns.len() > 512
        {
            self.record("export-denied").await?;
            bail!("Only read-only results can be exported in full");
        }
        self.session.check(self.actor, self.risk)?;
        let permit = CAPACITY
            .try_acquire()
            .map_err(|_| anyhow!("Too many active database requests"))?;
        let mut digest = Sha256::new();
        digest.update(source.id.as_bytes());
        digest.update(source.database.as_bytes());
        if source.engine == Engine::Elasticsearch {
            digest.update([0]);
            digest.update(crate::elastic::export_path(source, &self.operation)?);
        }
        let target = format!("{:x}", digest.finalize());
        self.record(&format!("export-started-{target:.16}")).await?;
        let read = self.transfer(&secret, original, cancel.clone(), output);
        // The PIT worker owns snapshot cleanup. Its cancellation path waits for the close response.
        let result = tokio::select! {
            result = tokio::time::timeout(DEADLINE, read) => {
                result.map_err(|_| anyhow!(Rejected("Export timed out"))).and_then(|result|result)
            },
            () = async {
                while self.session.active() && !cancel.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }, if source.engine!=Engine::Elasticsearch => Err(anyhow!(Rejected("Export cancelled"))),
        };
        drop(permit);
        match result {
            Ok(count) if self.session.target_is_current() && !cancel.load(Ordering::Acquire) => {
                self.record("export-read-complete").await?;
                Ok(ExportReceipt {
                    request: self,
                    count,
                })
            }
            result => {
                let (status, message) = if !self.session.active() {
                    ("export-revoked", "Database session closed")
                } else if cancel.load(Ordering::Acquire) {
                    ("export-cancelled", "Export cancelled")
                } else {
                    let message = result
                        .as_ref()
                        .err()
                        .and_then(|error| error.downcast_ref::<Rejected>())
                        .map_or("Could not export query results", |error| error.0);
                    ("export-failed", message)
                };
                self.record(status).await?;
                bail!(message)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grant, Source};
    use futures::StreamExt as _;
    use std::path::Path;
    use uuid::Uuid;

    fn source(path: &Path) -> Source {
        Source {
            engine: Engine::Sqlite,
            id: Uuid::new_v4(),
            name: "Export fixture".into(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: path.to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            route: Default::default(),
            production: false,
            read_only: false,
        }
    }

    #[tokio::test]
    async fn bounded_stream_rejects_changes_cancellation_and_late_errors() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("numbers.sqlite");
        std::fs::File::create_new(&database)?;
        let source = source(&database);
        let session = Session::new(source.clone(), Grant::Data);
        let mut connection = open_sqlite(&source, true).await?;
        connection.execute("CREATE TABLE ledger(id INTEGER PRIMARY KEY, note TEXT);
            WITH RECURSIVE numbers(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM numbers WHERE id < 8193)
            INSERT INTO ledger SELECT id, CASE WHEN id=2000 THEN printf('%040000d',42) ELSE 'original' END FROM numbers").await?;
        let audit = directory.path().join("audit.log");
        let prepare =
            |operation| Request::prepare(session.clone(), Actor::User, operation, audit.clone());
        let browse = Operation::Browse {
            object: "ledger".into(),
            offset: 200,
        };
        let names = prepare(browse.clone())
            .await?
            .execute(Zeroizing::default(), false)
            .await?;
        assert_eq!(names.columns, ["id", "note"]);
        assert_eq!(names.table_view, Some(crate::TableView::default()));
        assert!(names.table_origin.is_some());
        let (sender, mut receiver) = mpsc::channel(1);
        let job = prepare(browse.clone()).await?.stream_export(
            Zeroizing::default(),
            &names,
            Arc::default(),
            sender,
        );
        let reader = async {
            let mut count = 0;
            while let Some(batch) = receiver.next().await {
                assert!(batch.rows.len() <= BATCH_ROWS);
                assert!(!batch.truncated && batch.next.is_none());
                for row in batch.rows {
                    count += 1;
                    if row.first().and_then(Option::as_deref) == Some("2000") {
                        assert_eq!(
                            row.get(1).and_then(Option::as_ref).map(String::len),
                            Some(40000)
                        );
                    }
                }
            }
            count
        };
        let (result, count) = tokio::join!(job, reader);
        let receipt = result?;
        assert_eq!((count, receipt.rows()), (8193, 8193));
        receipt.finish(false).await?;
        for op in [
            Operation::Query("UPDATE ledger SET id = 3 WHERE id=2".into()),
            Operation::Describe("ledger".into()),
        ] {
            assert!(
                prepare(op)
                    .await?
                    .stream_export(
                        Zeroizing::default(),
                        &names,
                        Arc::default(),
                        mpsc::channel(1).0
                    )
                    .await
                    .is_err()
            );
        }
        let agent = Actor::Agent {
            thread: 1,
            call: Uuid::new_v4(),
        };
        assert!(
            Request::prepare(session.clone(), agent, browse.clone(), audit.clone())
                .await?
                .stream_export(
                    Zeroizing::default(),
                    &names,
                    Arc::default(),
                    mpsc::channel(1).0
                )
                .await
                .is_err()
        );
        let (sender, mut receiver) = mpsc::channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let job = prepare(browse.clone()).await?.stream_export(
            Zeroizing::default(),
            &names,
            cancel.clone(),
            sender,
        );
        let (outcome, ()) = tokio::join!(job, async {
            assert!(receiver.next().await.is_some());
            cancel.store(true, Ordering::Release);
        });
        assert!(outcome.is_err());
        connection
            .execute("UPDATE ledger SET note=X'0001' WHERE id=8193")
            .await?;
        let (sender, mut receiver) = mpsc::channel(1);
        let job = prepare(browse.clone()).await?.stream_export(
            Zeroizing::default(),
            &names,
            Arc::default(),
            sender,
        );
        let (outcome, seen) = tokio::join!(job, async {
            let mut seen = 0;
            while let Some(batch) = receiver.next().await {
                seen += batch.rows.len();
            }
            seen
        });
        assert!(seen >= 8000 && outcome.is_err());
        connection
            .execute("ALTER TABLE ledger ADD COLUMN more TEXT")
            .await?;
        let drift = prepare(browse.clone())
            .await?
            .stream_export(
                Zeroizing::default(),
                &names,
                Arc::default(),
                mpsc::channel(1).0,
            )
            .await;
        assert!(matches!(drift,Err(error) if error.to_string().contains("columns changed")));
        let pending = prepare(browse).await?;
        session.close();
        assert!(
            pending
                .stream_export(
                    Zeroizing::default(),
                    &names,
                    Arc::default(),
                    mpsc::channel(1).0
                )
                .await
                .is_err()
        );
        let log = std::fs::read_to_string(audit)?;
        assert!(
            log.contains("export-denied")
                && log.contains("export-cancelled")
                && log.contains("export-discarded")
        );
        assert!(!log.contains("ledger") && !log.contains("original"));
        Ok(())
    }
}
