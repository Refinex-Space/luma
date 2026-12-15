use super::{Request, client, request, send};
use crate::{Engine, MAX_BYTES, Operation, Page, Risk, Session, Source, sql::export::Rejected};
use anyhow::{Result, ensure};
use futures::SinkExt as _;
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const COLUMNS: [&str; 4] = ["_id", "_seq_no", "_primary_term", "_source"];
const BATCH: usize = 128;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const KEEP_ALIVE: &str = "1m";
const INCOMPLETE: Rejected = Rejected("Incomplete Elasticsearch export. Run the search again.");
const INDEX: Rejected =
    Rejected("Elasticsearch export requires a single concrete index with metadata access");
const NOT_SEARCH: Rejected = Rejected("Elasticsearch export requires an index or search result");
const OPEN: Rejected = Rejected("Could not open an Elasticsearch snapshot");
const CLOSE: Rejected = Rejected("Could not close the Elasticsearch snapshot");

fn uses_relative_time(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.values().any(uses_relative_time),
        Value::Array(clauses) => clauses.iter().any(uses_relative_time),
        Value::String(value) => value
            .strip_prefix("now")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['+', '-', '/'])),
        _ => false,
    }
}

struct Plan {
    index: String,
    options: Map<String, Value>,
    skip: u64,
    sort_len: usize,
    source: bool,
}

impl Plan {
    fn new(source: &Source, operation: &Operation, expected: &[String]) -> Result<Self> {
        ensure!(
            source.engine == Engine::Elasticsearch
                && matches!(operation, Operation::Browse { .. } | Operation::Query(_))
                && source.risk(operation)? == Risk::Read,
            NOT_SEARCH
        );
        ensure!(
            expected == COLUMNS,
            Rejected("Result columns changed. Run the query again.")
        );
        let search = request(source, operation)?;
        let index = search
            .path
            .strip_prefix('/')
            .and_then(|path| path.strip_suffix("/_search"))
            .ok_or(NOT_SEARCH)?;
        super::check_index(&source.database, index)?;
        ensure!(
            search.method == Method::POST && search.risk == Risk::Read,
            NOT_SEARCH
        );
        let mut options: Map<String, Value> =
            serde_json::from_str(search.body.as_deref().ok_or(NOT_SEARCH)?)?;
        // A PIT fixes the index contents but the server evaluates date math for each search.
        ensure!(
            !options.get("query").is_some_and(uses_relative_time),
            Rejected("Replace relative dates with fixed dates before exporting")
        );
        let from = options
            .remove("from")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let skip = if matches!(operation, Operation::Query(_)) {
            from
        } else {
            0
        };
        let source = options.get("_source").and_then(Value::as_bool) != Some(false);
        let mut sort = match options.remove("sort") {
            Some(Value::Array(sort)) => sort,
            _ => Vec::new(),
        };
        if sort.is_empty() && options.contains_key("query") {
            sort.push(json!({"_score":"desc"}));
        }
        sort.push(json!({"_shard_doc":"asc"}));
        let sort_len = sort.len();
        options.insert("sort".into(), Value::Array(sort));
        options.insert("size".into(), BATCH.into());
        Ok(Self {
            index: index.to_owned(),
            options,
            skip,
            sort_len,
            source,
        })
    }
}

#[derive(Deserialize)]
struct Shards {
    total: u64,
    successful: u64,
    failed: u64,
}

impl Shards {
    fn check(&self) -> Result<()> {
        ensure!(
            self.total != 0 && self.successful == self.total && self.failed == 0,
            INCOMPLETE
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Total {
    value: u64,
    relation: String,
}

#[derive(Deserialize)]
struct Hit {
    _index: String,
    _id: String,
    _seq_no: u64,
    _primary_term: u64,
    _source: Option<Box<RawValue>>,
    sort: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct Hits {
    total: Option<Total>,
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
struct Batch {
    _shards: Shards,
    timed_out: bool,
    terminated_early: Option<bool>,
    hits: Hits,
}

#[derive(Default)]
struct Cursor {
    total: Option<u64>,
    seen: u64,
    after: Vec<Box<RawValue>>,
    // With a primary sort, the shard document numbers can arrive in any order.
    // Index sparse 4096-document blocks, with at most 8 MiB of bitmaps per search.
    documents: HashMap<u64, Box<[u64; 64]>>,
}

impl Cursor {
    fn remember(&mut self, shard: u64) -> Result<()> {
        let block = shard >> 12;
        ensure!(
            self.documents.len() < 16384 || self.documents.contains_key(&block),
            Rejected("Sorted export is too large. Narrow the search or browse the index.")
        );
        let words = self
            .documents
            .entry(block)
            .or_insert_with(|| Box::new([0; 64]));
        let word = words
            .get_mut(((shard >> 6) & 63) as usize)
            .ok_or(INCOMPLETE)?;
        let bit = 1_u64 << (shard & 63);
        ensure!(*word & bit == 0, INCOMPLETE);
        *word |= bit;
        Ok(())
    }

    fn page(&mut self, plan: &Plan, batch: Batch) -> Result<Page> {
        batch._shards.check()?;
        ensure!(
            !batch.timed_out && !batch.terminated_early.unwrap_or(false),
            INCOMPLETE
        );
        if let Some(total) = batch.hits.total {
            ensure!(
                total.relation == "eq" && self.total.is_none_or(|count| count == total.value),
                INCOMPLETE
            );
            self.total = Some(total.value);
        }
        let total = self.total.ok_or(INCOMPLETE)?;
        let hits = batch.hits.hits;
        ensure!(
            hits.len() <= BATCH && (!hits.is_empty() || self.seen == total),
            INCOMPLETE
        );
        let mut page = Page::new(&COLUMNS);
        for hit in hits {
            ensure!(
                hit._index == plan.index
                    && !hit._id.is_empty()
                    && hit._primary_term > 0
                    && hit._source.is_some() == plan.source
                    && hit
                        ._source
                        .as_ref()
                        .is_none_or(|source| source.get().starts_with('{'))
                    && self.seen < total,
                INCOMPLETE
            );
            ensure!(hit.sort.len() == plan.sort_len, INCOMPLETE);
            let (last, keys) = hit.sort.split_last().ok_or(INCOMPLETE)?;
            let shard = last.get().parse::<u64>().map_err(|_| INCOMPLETE)?;
            ensure!(
                keys.iter().all(|key| !key.get().starts_with(['[', '{'])),
                INCOMPLETE
            );
            if !keys.is_empty() {
                self.remember(shard)?;
            }
            if let Some((previous, prefix)) = self.after.split_last()
                && keys
                    .iter()
                    .map(|key| key.get())
                    .eq(prefix.iter().map(|key| key.get()))
            {
                ensure!(
                    previous
                        .get()
                        .parse::<u64>()
                        .is_ok_and(|previous| previous < shard),
                    INCOMPLETE
                );
            }
            self.after = hit.sort;
            self.seen += 1;
            if self.seen <= plan.skip {
                continue;
            }
            // These are file batches, not clipped display cells. The HTTP response bounds the batch.
            page.rows.push(vec![
                Some(hit._id),
                Some(hit._seq_no.to_string()),
                Some(hit._primary_term.to_string()),
                hit._source.map(|source| source.get().to_owned()),
            ]);
            page.numeric_cells.push(vec![false, true, true, false]);
            page.binary_cells.push(vec![false; COLUMNS.len()]);
        }
        Ok(page)
    }

    fn body(&self, plan: &Plan, id: &str) -> Result<String> {
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(flatten)]
            options: &'a Map<String, Value>,
            pit: Value,
            track_total_hits: bool,
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            search_after: &'a [Box<RawValue>],
        }
        // Preserve the original sort tokens instead of passing them through f64.
        Ok(serde_json::to_string(&Body {
            options: &plan.options,
            pit: json!({"id":id, "keep_alive":KEEP_ALIVE}),
            track_total_hits: self.total.is_none(),
            search_after: &self.after,
        })?)
    }
}

struct Export {
    client: Client,
    session: Session,
    request_id: uuid::Uuid,
    audit: std::path::PathBuf,
    secret: Zeroizing<String>,
    plan: Plan,
    pages: mpsc::Sender<Page>,
}

impl Export {
    fn check(&self) -> Result<()> {
        ensure!(self.session.active(), Rejected("Database session closed"));
        ensure!(!self.pages.is_closed(), Rejected("Export cancelled"));
        Ok(())
    }

    async fn read(&self, request: Request, limit: usize) -> Result<Vec<u8>> {
        send(
            &self.client,
            self.session.source(),
            &self.secret,
            request,
            limit,
        )
        .await
    }

    async fn run(self) -> Result<u64> {
        self.check()?;
        let index = &self.plan.index;
        let resolve = Request::get(
            format!("/_resolve/index/{index}?expand_wildcards=none"),
            Risk::Metadata,
        );
        let bytes = self.read(resolve, MAX_BYTES).await.map_err(|_| INDEX)?;
        let resolution: Value = serde_json::from_slice(&bytes).map_err(|_| INDEX)?;
        ensure!(
            matches!(resolution.get("indices").and_then(Value::as_array).map(Vec::as_slice),
                Some([item]) if item.get("name").and_then(Value::as_str)==Some(index.as_str()))
                && ["aliases", "data_streams"].iter().all(|key| resolution
                    .get(key)
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)),
            INDEX
        );
        self.check()?;
        let open = Request {
            method: Method::POST,
            path: format!(
                "/{index}/_pit?keep_alive={KEEP_ALIVE}&allow_partial_search_results=false"
            ),
            body: None,
            risk: Risk::Read,
        };
        let bytes = self.read(open, MAX_BYTES).await.map_err(|_| OPEN)?;
        #[derive(Deserialize)]
        struct Snapshot {
            id: String,
        }
        let Snapshot { mut id } = serde_json::from_slice(&bytes).map_err(|_| OPEN)?;
        ensure!(!id.is_empty(), OPEN);
        let result = self.scan(&mut id, &bytes).await;
        if self.close(id).await.is_err() {
            crate::audit(
                &self.audit,
                self.request_id,
                &self.session,
                crate::Actor::User,
                Some(Risk::Read),
                "export-pit-close-unconfirmed",
            )
            .await?;
            return Err(CLOSE.into());
        }
        result
    }

    async fn close(&self, id: String) -> Result<()> {
        let close = Request {
            method: Method::DELETE,
            path: "/_pit".to_owned(),
            body: Some(json!({"id":id}).to_string()),
            risk: Risk::Read,
        };
        let closed = self.read(close, MAX_BYTES).await.map_err(|_| CLOSE)?;
        let reply: Value = serde_json::from_slice(&closed).map_err(|_| CLOSE)?;
        ensure!(
            reply.get("succeeded").and_then(Value::as_bool) == Some(true),
            CLOSE
        );
        Ok(())
    }

    async fn scan(&self, id: &mut String, opened: &[u8]) -> Result<u64> {
        #[derive(Deserialize)]
        struct Opened {
            _shards: Shards,
        }
        #[derive(Deserialize)]
        struct Updated {
            pit_id: String,
        }
        let opened: Opened = serde_json::from_slice(opened).map_err(|_| OPEN)?;
        opened._shards.check()?;
        let mut cursor = Cursor::default();
        loop {
            let slot = self
                .pages
                .reserve()
                .await
                .map_err(|_| Rejected("Export writer stopped"))?;
            self.check()?;
            let request = Request {
                method: Method::POST,
                path: "/_search?allow_partial_search_results=false".to_owned(),
                body: Some(cursor.body(&self.plan, id)?),
                risk: Risk::Read,
            };
            let bytes = self.read(request, MAX_RESPONSE).await?;
            // The server can rotate the ID even on a response we must reject.
            let updated: Updated = serde_json::from_slice(&bytes).map_err(|_| INCOMPLETE)?;
            ensure!(!updated.pit_id.is_empty(), INCOMPLETE);
            *id = updated.pit_id;
            self.check()?;
            let batch: Batch = serde_json::from_slice(&bytes).map_err(|_| INCOMPLETE)?;
            ensure!(batch._shards.total == opened._shards.total, INCOMPLETE);
            let done = batch.hits.hits.is_empty();
            let page = cursor.page(&self.plan, batch)?;
            self.check()?;
            if !page.rows.is_empty() {
                slot.send(page);
            }
            if done {
                return Ok(cursor.seen.saturating_sub(self.plan.skip));
            }
        }
    }
}

pub(crate) async fn stream_export(
    request: &crate::Request,
    secret: &str,
    expected: &[String],
    cancel: &AtomicBool,
    output: &mut futures::channel::mpsc::Sender<Page>,
) -> Result<u64> {
    let session = &request.session;
    let check = || -> Result<()> {
        ensure!(session.active(), Rejected("Database session closed"));
        ensure!(
            !cancel.load(Ordering::Acquire),
            Rejected("Export cancelled")
        );
        Ok(())
    };
    check()?;
    let plan = Plan::new(session.source(), &request.operation, expected)?;
    let client = client(session.source()).await?;
    check()?;
    let (sender, mut pages) = mpsc::channel(1);
    let export = Export {
        client,
        session: session.clone(),
        request_id: request.id,
        audit: request.audit.clone(),
        secret: Zeroizing::new(secret.to_owned()),
        plan,
        pages: sender,
    };
    // Dropping the consumer on timeout must not abort an in-flight open/search:
    // the owner can still receive the newest PIT identifier and close it.
    let worker = tokio::spawn(export.run());
    let forward: Result<()> = tokio::select! {
        result = async {
            while let Some(page) = pages.recv().await {
                check()?;
                output.send(page).await.map_err(|_| Rejected("Export writer stopped"))?;
            }
            Ok(())
        } => result,
        result = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                check()?;
            }
        } => result,
    };
    drop(pages);
    let finished = worker.await?;
    forward?;
    check()?;
    finished
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grant, TlsMode};
    use futures::StreamExt as _;
    use std::collections::HashSet;
    use uuid::Uuid;

    async fn seed(source: &Source, secret: &str, client: &Client, count: usize) -> Result<()> {
        use std::fmt::Write as _;
        for start in (0..count).step_by(500) {
            let mut body = String::new();
            let end = count.min(start + 500);
            for id in start..end {
                writeln!(body, r#"{{"create":{{"_id":"{id}"}}}}"#)?;
                let text = if id == 0 {
                    "x".repeat(crate::MAX_CELL * 2)
                } else {
                    "title".into()
                };
                writeln!(
                    body,
                    r#"{{"n":{id},"amount":123456789012345678.9012,"text":"{text}"}}"#
                )?;
            }
            let refresh = if end == count { "?refresh=true" } else { "" };
            let request = Request {
                method: Method::POST,
                path: format!("/{}/_bulk{refresh}", source.database),
                body: Some(body),
                risk: Risk::Write,
            };
            let reply: Value =
                serde_json::from_slice(&send(client, source, secret, request, MAX_BYTES).await?)?;
            ensure!(
                reply.get("errors") == Some(&Value::Bool(false)),
                "Could not seed export fixture"
            );
        }
        Ok(())
    }

    async fn check_closed(client: &Client, source: &Source, secret: &str) -> Result<()> {
        for _ in 0..40 {
            let status = Request::get(
                format!(
                    "/{}/_stats/search?filter_path=_all.total.search.open_contexts",
                    source.database
                ),
                Risk::Metadata,
            );
            let reply: Value =
                serde_json::from_slice(&send(client, source, secret, status, MAX_BYTES).await?)?;
            if reply
                .pointer("/_all/total/search/open_contexts")
                .and_then(Value::as_u64)
                == Some(0)
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!("Elasticsearch snapshot was not released")
    }

    #[tokio::test]
    #[ignore = "requires the isolated Elasticsearch fixture from script/test-database.mjs"]
    async fn live_export_exceeds_the_search_window_and_closes_snapshots() -> Result<()> {
        let source = Source {
            database: format!("export-{}", Uuid::new_v4().simple()),
            port: std::env::var("LUMA_DATABASE_TEST_ELASTICSEARCH_PORT")?.parse()?,
            read_only: false,
            ..source()
        };
        let secret = Zeroizing::new(std::env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        let client = client(&source).await?;
        let count = 10019;
        seed(&source, &secret, &client, count).await?;
        let session = Session::new(
            Source {
                read_only: true,
                ..source.clone()
            },
            Grant::None,
        );
        let cancel = AtomicBool::new(false);
        let browse = Operation::Browse {
            object: source.database.clone(),
            offset: 50,
        };
        let names = columns();
        let directory = tempfile::tempdir()?;
        let prepare = |session: &Session, operation: &Operation| {
            crate::Request::prepare(
                session.clone(),
                crate::Actor::User,
                operation.clone(),
                directory.path().join("audit"),
            )
        };
        let request = prepare(&session, &browse).await?;
        let (mut sender, mut receiver) = futures::channel::mpsc::channel(1);
        let export = async {
            let result = stream_export(&request, &secret, &names, &cancel, &mut sender).await;
            drop(sender);
            result
        };
        let consume = async {
            let mut ids = HashSet::new();
            let mut batches = 0;
            while let Some(page) = receiver.next().await {
                assert!(page.rows.len() <= BATCH && !page.truncated && page.next.is_none());
                assert_eq!(page.columns, names);
                batches += 1;
                for row in page.rows {
                    let [Some(id), Some(_), Some(_), Some(document)] = row.as_slice() else {
                        anyhow::bail!("Missing document")
                    };
                    assert!(ids.insert(id.parse::<usize>()?));
                    assert!(document.contains("123456789012345678.9012"));
                    if id == "0" {
                        assert!(document.len() > crate::MAX_CELL * 2);
                    }
                }
                if batches == 1 {
                    let insert = Request {
                        method: Method::PUT,
                        path: format!("/{}/_doc/new?refresh=true", source.database),
                        body: Some(json!({"n":count}).to_string()),
                        risk: Risk::Write,
                    };
                    send(&client, &source, &secret, insert, MAX_BYTES).await?;
                }
            }
            anyhow::Ok((ids.len(), batches))
        };
        let (result, received) = tokio::join!(export, consume);
        assert_eq!(result?, count as u64);
        let (actual, batches) = received?;
        assert_eq!(actual, count);
        assert!(batches > 1);
        check_closed(&client, &source, &secret).await?;

        let options = json!({"query":{"bool":{"filter":{"range":{"n":{"lt":491}}}}}, "_source":["n"], "sort":[{"n":"desc"}],"size":1,"from":133});
        let search = Operation::Query(format!("POST /{}/_search\n{options}", source.database));
        let (sender, mut receiver) = futures::channel::mpsc::channel(1);
        let request = prepare(&session, &search).await?;
        let preview = super::super::execute(session.source(), &secret, &search, Risk::Read).await?;
        let job =
            request.stream_export(secret.clone(), &preview, std::sync::Arc::default(), sender);
        let (receipt, ids) = tokio::join!(job, async {
            let mut ids = Vec::new();
            while let Some(batch) = receiver.next().await {
                for row in batch.rows {
                    let [Some(id), _, _, Some(document)] = row.as_slice() else {
                        panic!("Expected projection")
                    };
                    assert!(!document.contains("amount"));
                    ids.push(id.clone());
                }
            }
            ids
        });
        let receipt = receipt?;
        assert_eq!(receipt.rows(), 358);
        receipt.finish(false).await?;
        assert_eq!(
            ids,
            (0..358).rev().map(|id| id.to_string()).collect::<Vec<_>>()
        );
        check_closed(&client, &source, &secret).await?;

        let options =
            json!({"query":{"range":{"n":{"lt":300}}}, "_source":false, "size":1, "from":1});
        let search = Operation::Query(format!("GET /{}/_search\n{options}", source.database));
        let (mut sender, mut receiver) = futures::channel::mpsc::channel(1);
        let request = prepare(&session, &search).await?;
        let (result, received) = tokio::join!(
            async {
                let result = stream_export(&request, &secret, &names, &cancel, &mut sender).await;
                drop(sender);
                result
            },
            async {
                let mut count = 0;
                while let Some(page) = receiver.next().await {
                    assert!(page.rows.iter().all(|row| row.last() == Some(&None)));
                    count += page.rows.len();
                }
                count
            }
        );
        assert_eq!((result?, received), (299, 299));
        check_closed(&client, &source, &secret).await?;

        for interrupt in ["cancel", "revoke", "drop"] {
            let session = session.renew(Grant::None);
            let cancel = AtomicBool::new(false);
            let (mut sender, mut receiver) = futures::channel::mpsc::channel(0);
            let request = prepare(&session, &browse).await?;
            let mut export = Box::pin(stream_export(
                &request,
                &secret,
                &names,
                &cancel,
                &mut sender,
            ));
            tokio::select! {
                result=&mut export=>panic!("Expected backpressure but got {result:?}"),
                page=receiver.next()=>assert!(page.is_some()),
            }
            match interrupt {
                "cancel" => cancel.store(true, Ordering::Release),
                "revoke" => session.close(),
                _ => {}
            }
            if interrupt == "drop" {
                drop(export);
            } else {
                assert!(export.await.is_err());
            }
            check_closed(&client, &source, &secret).await?;
        }
        Ok(())
    }

    fn source() -> Source {
        Source {
            route: Default::default(),
            id: Uuid::new_v4(),
            name: "Elasticsearch export".into(),
            engine: Engine::Elasticsearch,
            host: "127.0.0.1".into(),
            port: 9200,
            user: "elastic".into(),
            database: "books".into(),
            tls: TlsMode::Disabled,
            ca_cert: String::new(),
            read_only: true,
            production: false,
        }
    }

    fn columns() -> Vec<String> {
        COLUMNS.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn export_only_accepts_a_bound_search_and_preserves_query_projection_and_sort() -> Result<()> {
        let source = source();
        for input in [
            r#"GET /books/_search
{"query":{"bool":{"filter":[{"range":{"created":{"gte":"now-7d/d"}}}]}}}"#,
            "GET /books/_doc/1",
            "DELETE /books/_doc/1?if_seq_no=1&if_primary_term=2",
            "PUT /books/_doc/1\n{}",
            "POST /other/_search",
            "POST /books,other/_search",
            "POST https://example.invalid/books/_search",
            "POST /books/_search\n{\"pit\":{\"id\":\"other\"}}",
            "POST /books/_search\n{\"search_after\":[1]}",
            "POST /books/_search\n{\"sort\":[{\"_shard_doc\":\"desc\"}]}",
            "POST /books/_search\n{\"size\":201}",
        ] {
            assert!(
                Plan::new(&source, &Operation::Query(input.into()), &columns()).is_err(),
                "{input}"
            );
        }
        let operation = Operation::Query("POST /books/_search\n{\"from\":12,\"size\":1,\"_source\":[\"title\"],\"sort\":[{\"year\":\"desc\"}],\"query\":{\"term\":{\"title\":\"example\"}}}".into());
        assert!(Plan::new(&source, &operation, &["wrong".to_owned()]).is_err());
        let plan = Plan::new(&source, &operation, &columns())?;
        assert_eq!(plan.skip, 12);
        assert_eq!(plan.options.get("_source"), Some(&json!(["title"])));
        assert_eq!(
            plan.options.get("sort"),
            Some(&json!([{"year":"desc"},{"_shard_doc":"asc"}]))
        );
        assert_eq!(
            plan.options.get("query"),
            Some(&json!({"term":{"title":"example"}}))
        );
        assert!(plan.options.get("from").is_none());
        assert_eq!(plan.options.get("size"), Some(&json!(BATCH)));
        let browse = Operation::Browse {
            object: "books".to_owned(),
            offset: 50,
        };
        let plan = Plan::new(&source, &browse, &columns())?;
        assert_eq!(plan.skip, 0);
        Ok(())
    }

    #[test]
    fn repeating_a_sorted_batch_cannot_replace_the_remaining_hits() -> Result<()> {
        let operation =
            Operation::Query("GET /books/_search\n{\"sort\":[{\"year\":\"asc\"}]}".into());
        let plan = Plan::new(&source(), &operation, &columns())?;
        let batch = br#"{
            "_shards":{"total":1,"successful":1,"failed":0},
            "timed_out":false,"hits":{"total":{"value":4,"relation":"eq"},"hits":[
                {"_index":"books","_id":"a","_seq_no":1,"_primary_term":1,"sort":[1,11],"_source":{}},
                {"_index":"books","_id":"b","_seq_no":2,"_primary_term":1,"sort":[123456789012345678.9012,22],"_source":{}}
            ]}}"#;
        let mut cursor = Cursor::default();
        cursor.page(&plan, serde_json::from_slice(batch)?)?;
        let next = cursor.body(&plan, "next")?;
        assert!(next.contains("\"search_after\":[123456789012345678.9012,22]"));
        assert!(cursor.page(&plan, serde_json::from_slice(batch)?).is_err());
        Ok(())
    }

    #[test]
    fn repeated_document_after_intervening_batches_is_rejected() -> Result<()> {
        let operation =
            Operation::Query("GET /books/_search\n{\"sort\":[{\"year\":\"asc\"}]}".into());
        let plan = Plan::new(&source(), &operation, &columns())?;
        let mut cursor = Cursor::default();
        let batch = |key: u64, shard: u64| -> Result<Batch> {
            Ok(serde_json::from_slice(&serde_json::to_vec(&json!({
                "_shards":{"total":1,"successful":1,"failed":0},
                "timed_out":false, "hits":{"total":{"value":3,"relation":"eq"},"hits":[
                    {"_index":"books","_id":shard.to_string(),"_seq_no":1,"_primary_term":1,"sort":[key,shard],"_source":{}}
                ]}
            }))?)?)
        };
        let first = cursor.page(&plan, batch(1, 5)?)?;
        assert_eq!(first.binary_cells, vec![vec![false; 4]]);
        cursor.page(&plan, batch(2, (1 << 32) + 5)?)?;
        assert!(cursor.page(&plan, batch(1, 5)?).is_err());
        Ok(())
    }

    #[test]
    fn invalid_snapshot_batches_are_never_sent_as_complete_results() -> Result<()> {
        let plan = Plan::new(
            &source(),
            &Operation::Browse {
                object: "books".into(),
                offset: 0,
            },
            &columns(),
        )?;
        let batch = json!({
            "pit_id":"next", "_shards":{"total":1,"successful":1,"failed":0},
            "timed_out":false, "hits":{"total":{"value":1,"relation":"eq"},"hits":[
                {"_index":"books","_id":"first","_seq_no":1,"_primary_term":1,"sort":[42],"_source":{"score":3}}
            ]}
        });
        let decode = |value: &Value| -> Result<()> {
            let mut cursor = Cursor::default();
            cursor.page(&plan, serde_json::from_slice(&serde_json::to_vec(value)?)?)?;
            Ok(())
        };
        decode(&batch)?;
        for (path, value) in [
            ("/_shards/failed", json!(1)),
            ("/_shards/successful", json!(0)),
            ("/timed_out", json!(true)),
            ("/hits/total/relation", json!("gte")),
            ("/hits/hits/0/_index", json!("other")),
            ("/hits/hits/0/sort", json!([])),
            ("/hits/hits/0/sort", json!([1, 2])),
            ("/hits/hits/0/sort", json!([null])),
            ("/hits/hits/0/_source", Value::Null),
            ("/hits/hits", json!([])),
        ] {
            let mut invalid = batch.clone();
            *invalid.pointer_mut(path).expect("fixture path") = value;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        let mut cursor = Cursor::default();
        let mut two = batch;
        *two.pointer_mut("/hits/total/value").expect("total") = json!(2);
        let response = serde_json::to_vec(&two)?;
        cursor.page(&plan, serde_json::from_slice(&response)?)?;
        assert!(
            cursor
                .page(&plan, serde_json::from_slice(&response)?)
                .is_err()
        );
        Ok(())
    }
}
