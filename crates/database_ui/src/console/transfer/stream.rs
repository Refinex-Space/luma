mod wizard;
use super::*;
use database_core::{Actor, Request, Risk, Session};
use futures::{StreamExt as _, channel::mpsc};
use gpui_tokio::Tokio;
use std::{
    io::BufWriter,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use tempfile::NamedTempFile;

const FAILED: &str = "Could not export query results";
const CANCELLED: &str = "Export cancelled";
const STALE: &str = "Results changed. Run the query again.";

#[derive(Default, Clone)]
struct Signal {
    cancelled: Arc<AtomicBool>,
    rows: Arc<AtomicU64>,
}

impl Signal {
    fn check(&self, session: &Session) -> TransferResult<()> {
        if !session.target_is_current() {
            return Err(t(STALE));
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err(t(CANCELLED));
        }
        Ok(())
    }
}

pub(in crate::console) struct Progress {
    signal: Signal,
    _pulse: Task<()>,
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Progress {
    fn start<T: 'static>(cx: &mut Context<T>) -> Self {
        let pulse = cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(160))
                    .await;
                if view.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            signal: Signal::default(),
            _pulse: pulse,
        }
    }

    pub(in crate::console) fn cancel(&self) {
        self.signal.cancelled.store(true, Ordering::Release);
    }

    pub(in crate::console) fn status(&self, cx: &Context<Console>) -> impl IntoElement {
        let rows = self.signal.rows.load(Ordering::Relaxed);
        let stopping = self.signal.cancelled.load(Ordering::Acquire);
        h_flex()
            .gap_1()
            .child(SpinnerLabel::new())
            .child(
                Label::new(format!(
                    "{} · {rows}",
                    if stopping {
                        t("Cancelling…")
                    } else {
                        t("Exporting rows")
                    }
                ))
                .size(LabelSize::Small),
            )
            .child(
                Button::new("cancel-export", t("Cancel export"))
                    .label_size(LabelSize::Small)
                    .disabled(stopping)
                    .on_click(cx.listener(|view, _, _, cx| {
                        if let Some(job) = &view.exporting {
                            job.cancel();
                            cx.notify();
                        }
                    })),
            )
    }
}

pub(in crate::console) fn new_file(path: &Path) -> TransferResult<NamedTempFile> {
    if path.symlink_metadata().is_ok() {
        return Err(t("Choose a new file. Existing files cannot be replaced."));
    }
    NamedTempFile::new_in(path.parent().ok_or_else(|| t(FAILED))?).map_err(|_| t(FAILED))
}

fn publish(
    file: NamedTempFile,
    path: &Path,
    signal: &Signal,
    session: &Session,
) -> TransferResult<()> {
    signal.check(session)?;
    persist_new(file, path)
}

pub(in crate::console) fn persist_new(file: NamedTempFile, path: &Path) -> TransferResult<()> {
    file.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            t("Choose a new file. Existing files cannot be replaced.")
        } else {
            t(FAILED)
        }
    })?;
    Ok(())
}

fn write_batch(
    writer: &mut impl std::io::Write,
    format: &Format,
    engine: Engine,
    batch: &Page,
    first: bool,
) -> TransferResult<()> {
    let rows = result_rows(batch, None)?;
    let failed = t(FAILED);
    match format {
        Format::Json => {
            for (index, row) in rows.iter().enumerate() {
                if !first || index != 0 {
                    writer.write_all(b",").map_err(|_| failed)?;
                }
                if engine == Engine::Elasticsearch {
                    #[derive(serde::Serialize)]
                    struct Document<'a> {
                        _id: &'a str,
                        _seq_no: &'a RawValue,
                        _primary_term: &'a RawValue,
                        _source: Option<&'a RawValue>,
                    }
                    let [
                        Cell::Text(id),
                        Cell::Number(sequence),
                        Cell::Number(term),
                        source,
                    ] = row.as_slice()
                    else {
                        return Err(failed);
                    };
                    let source = match source {
                        Cell::Text(text) => {
                            Some(serde_json::from_str::<&RawValue>(text).map_err(|_| failed)?)
                        }
                        Cell::Null => None,
                        _ => return Err(failed),
                    };
                    serde_json::to_writer(
                        &mut *writer,
                        &Document {
                            _id: id,
                            _seq_no: sequence,
                            _primary_term: term,
                            _source: source,
                        },
                    )
                    .map_err(|_| failed)?;
                } else {
                    let record: indexmap::IndexMap<_, _> = batch.columns.iter().zip(row).collect();
                    serde_json::to_writer(&mut *writer, &record).map_err(|_| failed)?;
                }
            }
        }
        Format::Csv => {
            let mut csv = csv::Writer::from_writer(writer);
            for row in &rows {
                csv.write_record(row.iter().map(csv_cell))
                    .map_err(|_| failed)?;
            }
            csv.flush().map_err(|_| failed)?;
        }
        Format::Insert(table) => {
            let sql = insert_sql(table, engine, &batch.columns, &rows)?;
            writeln!(writer, "{sql}").map_err(|_| failed)?;
        }
    }
    Ok(())
}

async fn stage(
    mut file: NamedTempFile,
    session: Session,
    columns: Vec<String>,
    format: Format,
    signal: Signal,
    mut batches: mpsc::Receiver<Page>,
) -> TransferResult<NamedTempFile> {
    let failed = t(FAILED);
    let mut writer = BufWriter::with_capacity(128 * 1024, file.as_file_mut());
    match &format {
        Format::Json => writer.write_all(b"[").map_err(|_| failed)?,
        Format::Csv => writer
            .write_all(&csv_bytes(&columns, &[])?)
            .map_err(|_| failed)?,
        Format::Insert(table) => {
            identifier(table, session.source().engine)?;
        }
    }
    let mut count = 0;
    while let Some(batch) = batches.next().await {
        signal.check(&session)?;
        if batch.columns != columns {
            return Err(t(STALE));
        }
        write_batch(
            &mut writer,
            &format,
            session.source().engine,
            &batch,
            count == 0,
        )?;
        count += batch.rows.len() as u64;
        signal.rows.store(count, Ordering::Release);
    }
    signal.check(&session)?;
    if matches!(format, Format::Json) {
        writer.write_all(b"]").map_err(|_| failed)?;
    }
    writer.flush().map_err(|_| failed)?;
    drop(writer);
    file.as_file().sync_all().map_err(|_| failed)?;
    Ok(file)
}

struct FileExport {
    session: Session,
    operation: Operation,
    page: Arc<Page>,
    format: Format,
    signal: Signal,
    audit: std::path::PathBuf,
    credential: bool,
}

impl FileExport {
    async fn save(
        self,
        path: std::path::PathBuf,
        check: impl Fn(&gpui::AsyncApp) -> TransferResult<()>,
        cx: &mut gpui::AsyncApp,
    ) -> TransferResult<u64> {
        let Self {
            session,
            operation,
            page,
            format,
            signal,
            audit,
            credential,
        } = self;
        check(cx)?;
        let file = cx
            .background_spawn({
                let path = path.clone();
                async move { new_file(&path) }
            })
            .await?;
        let secret = cx
            .update(|cx| crate::read_secret(&session, credential, cx))
            .await
            .map_err(|error| {
                for message in [
                    t("Saved credential missing. Edit the data source"),
                    t("Invalid credential encoding"),
                    t("Cannot read system credentials"),
                ] {
                    if message == error.to_string() {
                        return message;
                    }
                }
                t(STALE)
            })?;
        check(cx)?;
        let (sender, receiver) = mpsc::channel(1);
        let database = Tokio::spawn_result(cx, {
            let session = session.clone();
            let original = page.clone();
            let operation = operation.clone();
            let cancelled = signal.cancelled.clone();
            async move {
                Request::prepare(session, Actor::User, operation, audit)
                    .await?
                    .stream_export(secret, &original, cancelled, sender)
                    .await
            }
        });
        let writer = cx.background_spawn(stage(
            file,
            session.clone(),
            page.export_columns(session.source().engine),
            format,
            signal.clone(),
            receiver,
        ));
        let (read, written) = futures::join!(database, writer);
        let receipt = match read {
            Ok(receipt) => receipt,
            Err(error) => {
                written?;
                return Err(export_message(&error));
            }
        };
        let count = receipt.rows();
        let publication = async {
            let file = written?;
            check(cx)?;
            if signal.rows.load(Ordering::Acquire) != count {
                return Err(t("Incomplete result data"));
            }
            cx.background_spawn({
                let session = session.clone();
                let signal = signal.clone();
                async move { publish(file, &path, &signal, &session) }
            })
            .await
        }
        .await;
        let published = publication.is_ok();
        if Tokio::spawn_result(cx, receipt.finish(published))
            .await
            .is_err()
        {
            return Err(if published {
                t("File saved, but the export audit could not be completed.")
            } else {
                t("Cannot write database audit log")
            });
        }
        publication?;
        Ok(count)
    }
}

impl Console {
    pub(super) fn can_export_all(&self) -> bool {
        if self.execution.manual() {
            return false;
        }
        match (&self.source.engine, &self.operation) {
            (Engine::Redis, Operation::Browse { .. }) => self
                .page
                .as_ref()
                .is_some_and(|page| page.redis_type.is_some()),
            (Engine::Elasticsearch, Operation::Browse { .. }) => true,
            (Engine::Elasticsearch, Operation::Query(text)) => text
                .trim()
                .lines()
                .next()
                .is_some_and(|line| line.trim().ends_with("/_search")),
            (_, Operation::Browse { .. }) if self.source.engine.is_sql() => self
                .page
                .as_ref()
                .is_some_and(|page| page.table_origin.is_some()),
            _ => self.sql_result(),
        }
    }

    pub(super) fn export_all(
        &mut self,
        format: Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.exporting.is_some() || !self.can_export_all() {
            return;
        }
        let Some(page) = self.page.clone().filter(|page| self.current_page(page, cx)) else {
            return;
        };
        let Ok((session, credential)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let operation = self.operation.clone();
        if !matches!(self.source.risk(&operation), Ok(Risk::Read)) {
            return;
        }
        let (label, query) = match &operation {
            Operation::Browse { object, .. } if self.source.engine == Engine::Redis => (
                t("Read this key from the beginning. Concurrent changes can affect the result."),
                object,
            ),
            Operation::Browse { object, .. } if self.source.engine == Engine::Elasticsearch => (
                t("Read all documents from this index in a new snapshot."),
                object,
            ),
            Operation::Query(text) if self.source.engine == Engine::Elasticsearch => (
                t("Re-run this search in a snapshot, retaining from and ignoring page size."),
                text,
            ),
            Operation::Browse { object, .. } => (
                if page
                    .table_view
                    .as_ref()
                    .is_some_and(|view| !view.filters.is_empty())
                {
                    t("Read all matching rows on a separate connection.")
                } else {
                    t("Read the entire table on a separate connection.")
                },
                object,
            ),
            Operation::Query(text) => (
                t("Run the original query again, including any LIMIT clause."),
                text,
            ),
            _ => return,
        };
        let applied = super::super::browse::summary(&page);
        let message = format!(
            "{}\n{label}\n{}\n\n{query}\n{applied}",
            self.target(),
            t("Results may have changed since the preview. Only a new file can be created.")
        );
        let prompt = window.prompt(
            gpui::PromptLevel::Info,
            t("Export all rows?"),
            Some(&message),
            &[t("Cancel"), t("Choose file…")],
            cx,
        );
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        let job = Progress::start(cx);
        let signal = job.signal.clone();
        self.exporting = Some(job);
        self.export_status = None;
        self.error = None;
        cx.spawn(async move |view, cx| {
            let result = async {
                if prompt.await != Ok(1) {
                    return Ok(None);
                }
                let check = |cx: &gpui::AsyncApp| -> TransferResult<()> {
                    signal.check(&session)?;
                    if !view
                        .read_with(cx, |view, cx| {
                            view.current_page(&page, cx)
                                && !view.execution.manual()
                                && view.operation == operation
                        })
                        .unwrap_or(false)
                    {
                        return Err(t(STALE));
                    }
                    Ok(())
                };
                check(cx)?;
                let path = view
                    .read_with(cx, |_, cx| {
                        cx.prompt_for_new_path(
                            &std::env::home_dir().unwrap_or_default(),
                            Some(file_name(&format)),
                        )
                    })
                    .map_err(|_| t(STALE))?;
                let Some(path) = path.await.map_err(|_| t(FAILED))?.map_err(|_| t(FAILED))? else {
                    return Ok(None);
                };
                check(cx)?;
                FileExport {
                    session: session.clone(),
                    operation: operation.clone(),
                    page: page.clone(),
                    format,
                    signal: signal.clone(),
                    audit,
                    credential,
                }
                .save(path, check, cx)
                .await
                .map(Some)
            }
            .await;
            view.update(cx, |view, cx| view.finish_export(result, cx))
                .log_err();
        })
        .detach();
        cx.notify();
    }

    fn finish_export(&mut self, result: TransferResult<Option<u64>>, cx: &mut Context<Self>) {
        self.exporting = None;
        match result {
            Ok(Some(count)) => {
                self.export_status = Some(format!("{} · {count}", t("Rows exported")).into())
            }
            Ok(None) => {}
            Err(reason) if reason == t(CANCELLED) => self.export_status = Some(t(CANCELLED).into()),
            Err(reason) => self.error = Some(reason.into()),
        }
        cx.notify();
    }

    pub(super) fn export_page(&mut self, format: Format, cx: &mut Context<Self>) {
        self.export_cells(format, None, cx)
    }

    pub(super) fn export_selection(&mut self, format: Format, cx: &mut Context<Self>) {
        if let Some(area) = self.selected_area() {
            self.export_cells(format, Some(area), cx);
        }
    }

    fn export_cells(
        &mut self,
        format: Format,
        area: Option<crate::console::grid::Area>,
        cx: &mut Context<Self>,
    ) {
        let Some(page) = self.page.clone().filter(|page| self.current_page(page, cx)) else {
            return;
        };
        if self.exporting.is_some() {
            return;
        }
        let Ok((session, _)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let engine = self.source.engine;
        self.error = None;
        self.export_status = None;
        let job = Progress::start(cx);
        let signal = job.signal.clone();
        self.exporting = Some(job);
        cx.spawn(async move |view, cx| {
            let result = async {
                let name = file_name(&format);
                let (bytes, count) = cx
                    .background_spawn({
                        let page = page.clone();
                        async move {
                            let selected = area
                                .map(|area| area.project(&page, false).ok_or_else(|| t(STALE)))
                                .transpose()?;
                            let export = selected.as_ref().unwrap_or(&page);
                            file_bytes(export, engine, &format)
                                .map(|bytes| (bytes, export.rows.len() as u64))
                        }
                    })
                    .await?;
                signal.check(&session)?;
                let path = view
                    .read_with(cx, |view, cx| {
                        view.current_page(&page, cx).then(|| {
                            cx.prompt_for_new_path(
                                &std::env::home_dir().unwrap_or_default(),
                                Some(name),
                            )
                        })
                    })
                    .map_err(|_| t(STALE))?
                    .ok_or_else(|| t(STALE))?;
                let Some(path) = path.await.map_err(|_| t(FAILED))?.map_err(|_| t(FAILED))? else {
                    return Ok(None);
                };
                if !view
                    .read_with(cx, |view, cx| view.current_page(&page, cx))
                    .unwrap_or(false)
                {
                    return Err(t(STALE));
                }
                cx.background_spawn(async move {
                    let mut file = new_file(&path)?;
                    file.write_all(&bytes).map_err(|_| t(FAILED))?;
                    file.as_file().sync_all().map_err(|_| t(FAILED))?;
                    publish(file, &path, &signal, &session)
                })
                .await?;
                Ok(Some(count))
            }
            .await;
            view.update(cx, |view, cx| view.finish_export(result, cx))
                .log_err();
        })
        .detach();
        cx.notify();
    }
}

fn file_name(format: &Format) -> &'static str {
    match format {
        Format::Json => "results.json",
        Format::Csv => "results.csv",
        Format::Insert(_) => "results.sql",
    }
}

fn export_message(error: &anyhow::Error) -> &'static str {
    match error.to_string().as_str() {
        "Redis key changed or could not be read completely" => {
            t("Redis key changed or could not be read completely")
        }
        "Redis set and hash exports are limited to 262144 members" => {
            t("Redis set and hash exports are limited to 262144 members")
        }
        "Elasticsearch export requires a single concrete index with metadata access" => {
            t("Elasticsearch export requires a single concrete index with metadata access")
        }
        "Elasticsearch export requires an index or search result" => {
            t("Elasticsearch export requires an index or search result")
        }
        "Replace relative dates with fixed dates before exporting" => {
            t("Replace relative dates with fixed dates before exporting")
        }
        "Sorted export is too large. Narrow the search or browse the index." => {
            t("Sorted export is too large. Narrow the search or browse the index.")
        }
        "Elasticsearch export response exceeds 8 MiB" => {
            t("Elasticsearch export response exceeds 8 MiB")
        }
        "Could not open an Elasticsearch snapshot" => t("Could not open an Elasticsearch snapshot"),
        "Could not close the Elasticsearch snapshot" => {
            t("Could not close the Elasticsearch snapshot")
        }
        "Incomplete Elasticsearch export. Run the search again." => {
            t("Incomplete Elasticsearch export. Run the search again.")
        }
        "Export row exceeds 8 MiB" => t("Export row exceeds 8 MiB"),
        "Binary previews cannot be exported" => t("Binary previews cannot be exported"),
        "Result columns changed. Run the query again." => {
            t("Result columns changed. Run the query again.")
        }
        "Export timed out" => t("Export timed out"),
        "Export cancelled" => t(CANCELLED),
        "Database session closed" => t(STALE),
        "Cannot write database audit log" => t("Cannot write database audit log"),
        "Too many active database requests" => t("Too many active database requests"),
        _ => t(FAILED),
    }
}

#[cfg(test)]
pub(crate) use tests::test_export;
#[cfg(test)]
mod tests {
    use super::*;
    use database_core::Grant;
    use gpui::VisualTestContext;
    use std::{
        fs as files,
        io::{BufRead as _, BufReader},
    };
    use uuid::Uuid;

    fn wait_for_file(view: &Entity<Console>, cx: &mut VisualTestContext) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| view.exporting.is_none()) {
                return;
            }
            std::thread::yield_now();
        }
        panic!("Full export did not finish");
    }

    fn save(view: &Entity<Console>, format: Format, path: &Path, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| view.export_all(format, window, cx));
        cx.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "Missing confirmation before re-running a query"
        );
        cx.simulate_prompt_answer("Choose file…");
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(path.to_owned()));
        wait_for_file(view, cx);
        view.read_with(cx, |view, _| {
            assert!(view.error.is_none(), "{:?}", view.error)
        });
    }

    async fn open_result(
        panel: &Entity<DatabasePanel>,
        source: &Source,
        op: Operation,
        cx: &mut VisualTestContext,
    ) -> Entity<Console> {
        let workspace = panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .expect("workspace");
        // Match open_at: the preview and its subsequent export belong to one native session.
        let _binding = panel
            .update(cx, |panel, _| panel.bind_query(source))
            .expect("native target");
        let page = cx
            .update(|window, cx| {
                DatabasePanel::run(panel.clone(), source.clone(), op.clone(), window, cx)
            })
            .await
            .expect("real first page");
        assert!(page.rows.len() <= MAX_ROWS && (page.next.is_some() || page.truncated));
        cx.update(|window, cx| open(panel.clone(), source.clone(), op, Some(page), window, cx));
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("console")
    }

    pub(crate) async fn test_export(
        panel: &Entity<DatabasePanel>,
        source: &Source,
        cx: &mut VisualTestContext,
    ) {
        let output = tempfile::tempdir().expect("export dir");
        if matches!(source.engine, Engine::Redis | Engine::Elasticsearch) {
            let object = if source.engine == Engine::Redis {
                "export_queue"
            } else {
                "export_docs"
            };
            let view = open_result(
                panel,
                source,
                Operation::Browse {
                    object: object.into(),
                    offset: 0,
                },
                cx,
            )
            .await;
            let json = output.path().join("export.json");
            save(&view, Format::Json, &json, cx);
            let records: Vec<serde_json::Value> =
                serde_json::from_slice(&files::read(json).expect("saved file"))
                    .expect("valid JSON");
            assert_eq!(records.len(), 257);
            if source.engine == Engine::Redis {
                assert_eq!(
                    records
                        .last()
                        .and_then(|row| row.get("Value"))
                        .and_then(|value| value.as_str()),
                    Some("item-256")
                );
            } else {
                let mut numbers = records
                    .iter()
                    .map(|row| {
                        row.pointer("/_source/serial")
                            .and_then(|value| value.as_u64())
                            .expect("original document")
                    })
                    .collect::<Vec<_>>();
                numbers.sort_unstable();
                assert_eq!(numbers, (0..257).collect::<Vec<_>>());
            }
            let csv = output.path().join("export.csv");
            save(&view, Format::Csv, &csv, cx);
            let mut reader = csv::Reader::from_path(csv).expect("open CSV");
            assert_eq!(
                reader
                    .records()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("valid CSV")
                    .len(),
                257
            );
            return;
        }
        let view = open_result(
            panel,
            source,
            Operation::Browse {
                object: "export_probe".into(),
                offset: 200,
            },
            cx,
        )
        .await;
        for format in [
            Format::Json,
            Format::Csv,
            Format::Insert("export_probe".into()),
        ] {
            let name = file_name(&format);
            let path = output.path().join(name);
            save(&view, format, &path, cx);
            let body = files::read_to_string(&path).expect("read export");
            assert_eq!(body.matches("12345678901234567890.12345678").count(), 1031);
            match name {
                "results.csv" => {
                    let mut reader = csv::Reader::from_reader(body.as_bytes());
                    assert_eq!(reader.records().count(), 1031);
                    assert!(body.contains("'=example") && body.contains("\\N"));
                }
                "results.json" => {
                    let rows: Vec<serde_json::Value> =
                        serde_json::from_str(&body).expect("valid JSON");
                    assert_eq!(rows.len(), 1031);
                    assert!(
                        rows.iter()
                            .any(|row| row.get("title").is_some_and(|value| value.is_null()))
                    );
                    assert!(
                        rows.iter().any(
                            |row| row.get("title").and_then(|value| value.as_str()) == Some("")
                        )
                    );
                }
                _ => assert!(body.contains("O''Brien") && body.matches("INSERT INTO").count() > 1),
            }
        }
        let query = "SELECT id, title FROM export_probe ORDER BY id LIMIT 301";
        let view = open_result(panel, source, Operation::Query(query.into()), cx).await;
        view.update_in(cx, |view, window, cx| {
            view.editor
                .update(cx, |editor, cx| editor.set_text("SELECT 1", window, cx))
        });
        let path = output.path().join("limited.json");
        save(&view, Format::Json, &path, cx);
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&files::read(&path).expect("query export")).expect("valid JSON");
        assert_eq!(rows.len(), 301);
        assert_eq!(
            rows.last()
                .and_then(|row| row.get("id"))
                .and_then(|value| value.as_i64()),
            Some(301)
        );
    }

    #[gpui::test]
    async fn sqlite_export_large_file_cancellation_and_no_clobber(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("test directory");
        let database = dir.path().join("stream.sqlite");
        files::File::create_new(&database).expect("SQLite file");
        let source = Source {
            id: Uuid::new_v4(),
            name: "large".into(),
            engine: Engine::Sqlite,
            host: String::new(),
            user: String::new(),
            database: database.to_string_lossy().into_owned(),
            port: 0,
            tls: false.into(),
            route: Default::default(),
            ca_cert: String::new(),
            read_only: true,
            production: false,
        };
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(crate::tests::Audit(dir.path().join("audit.log")));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, crate::add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("panel");
        let session = Session::new(source.clone(), Grant::None);
        panel.update(cx, |panel, _| {
            panel.sources.push(crate::Saved {
                source: source.clone(),
                group: String::new(),
                credential: false,
            });
            panel.connections.insert(
                source.id,
                crate::Connection {
                    session: session.clone(),
                    revision: Uuid::new_v4(),
                    columns: Default::default(),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
        });
        let row_count = if std::env::var_os("LUMA_DATABASE_MILLION_ROWS").is_some() {
            1_000_003usize
        } else {
            100_003usize
        };
        let query = format!(
            "WITH RECURSIVE series(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM series WHERE n < {row_count}) SELECT n, '{}' AS note FROM series",
            "z".repeat(256)
        );
        let view = open_result(&panel, &source, Operation::Query(query), cx).await;
        let output = dir.path().join("large.csv");
        let started = Instant::now();
        save(&view, Format::Csv, &output, cx);
        let size = files::metadata(&output).expect("complete CSV").len();
        println!(
            "SQLite CSV {row_count} rows, {size} bytes, {:?}",
            started.elapsed()
        );
        assert!(size > (row_count * 256) as u64);
        let reader = BufReader::new(files::File::open(&output).expect("read CSV"));
        let mut lines = reader.lines();
        assert_eq!(
            lines.next().transpose().expect("CSV header").as_deref(),
            Some("n,note")
        );
        let mut count = 0;
        for line in lines {
            count += 1;
            let line = line.expect("exported row");
            let (ordinal, note) = line.split_once(',').expect("CSV data");
            assert_eq!(ordinal.parse::<usize>().expect("row number"), count);
            assert_eq!(note.len(), 256);
        }
        assert_eq!(count, row_count);
        let target = dir.path().join("cancelled.csv");
        view.update_in(cx, |view, window, cx| {
            view.export_all(Format::Csv, window, cx)
        });
        cx.simulate_prompt_answer("Choose file…");
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                view.exporting
                    .as_ref()
                    .expect("active")
                    .signal
                    .rows
                    .load(Ordering::Acquire)
                    > 0
            }) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        view.update_in(cx, |view, window, cx| view.stop(window, cx));
        wait_for_file(&view, cx);
        assert!(!target.exists());
        assert!(view.read_with(cx, |view, _| view.export_status.as_deref()
            == Some(t(CANCELLED))));
        let signal = Signal::default();
        let staged = new_file(&target).expect("stage");
        files::write(&target, b"competing file").expect("create competing file");
        assert!(publish(staged, &target, &signal, &session).is_err());
        assert_eq!(files::read(&target).expect("preserved"), b"competing file");
        let closed = dir.path().join("closed");
        let staged = new_file(&closed).expect("stage");
        session.close();
        assert!(publish(staged, &closed, &signal, &session).is_err());
        assert!(!closed.exists());
        assert_eq!(
            files::read_dir(dir.path())
                .expect("no temporary files")
                .count(),
            4
        );
    }
}
