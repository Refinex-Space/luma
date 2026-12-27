pub mod discover;
mod export;
pub(crate) use export::stream_export;

use crate::{MAX_BYTES, MAX_CELL, MAX_ROWS, Operation, Page, Risk, Source};
use anyhow::{Result, bail, ensure};
use reqwest::{
    Client, Method,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
    redirect::Policy,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::time::Duration;

const SEARCH_SIZE: u64 = 50;
const MAX_WINDOW: u64 = 10_000;

struct Request {
    method: Method,
    path: String,
    body: Option<String>,
    risk: Risk,
}

impl Request {
    fn get(path: impl Into<String>, risk: Risk) -> Self {
        Self {
            method: Method::GET,
            path: path.into(),
            body: None,
            risk,
        }
    }
}

fn safe_segment(input: &str) -> bool {
    !input.is_empty()
        && input != "."
        && input != ".."
        && input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

pub(crate) fn export_path(source: &Source, operation: &Operation) -> Result<String> {
    Ok(request(source, operation)?.path)
}

fn valid_index(index: &str) -> bool {
    index.len() <= 255
        && safe_segment(index)
        && !index.starts_with(['.', '_', '-'])
        && !index.bytes().any(|byte| byte.is_ascii_uppercase())
}

fn check_index(selected: &str, index: &str) -> Result<()> {
    ensure!(
        valid_index(index) && (selected.is_empty() || selected == index),
        "Specify one allowed Elasticsearch index"
    );
    Ok(())
}

fn valid_query(query: &Value, depth: usize) -> bool {
    let Some(clauses) = query
        .as_object()
        .filter(|clauses| clauses.len() == 1 && depth <= 6)
    else {
        return false;
    };
    clauses.iter().all(|(operator, operand)| {
        let Some(fields) = operand.as_object() else {
            return false;
        };
        let scalar = |value: &Value| value.is_string() || value.is_number() || value.is_boolean();
        match operator.as_str() {
            "match_all" => fields.is_empty(),
            "match" | "match_phrase" | "term" => fields.len() == 1 && fields.values().all(scalar),
            "exists" => fields.len() == 1 && operand.get("field").is_some_and(Value::is_string),
            "range" => {
                fields.len() == 1
                    && fields.values().all(|rules| {
                        rules.as_object().is_some_and(|rules| {
                            !rules.is_empty()
                                && rules.iter().all(|(bound, value)| {
                                    matches!(bound.as_str(), "gte" | "gt" | "lte" | "lt")
                                        && scalar(value)
                                })
                        })
                    })
            }
            "bool" => {
                !fields.is_empty()
                    && fields.iter().all(|(name, filters)| {
                        matches!(name.as_str(), "filter" | "must" | "must_not" | "should")
                            && match filters.as_array() {
                                Some(items) => {
                                    items.len() <= 20
                                        && items.iter().all(|item| valid_query(item, depth + 1))
                                }
                                None => valid_query(filters, depth + 1),
                            }
                    })
            }
            _ => false,
        }
    })
}

fn search(index: &str, mut body: Value) -> Result<Request> {
    let Some(options) = body.as_object_mut() else {
        bail!("Expected a JSON object")
    };
    for (name, value) in options.iter() {
        let allowed = match name.as_str() {
            "query" => valid_query(value, 0),
            "from" => value.as_u64().is_some(),
            "size" => value.as_u64().is_some_and(|count| count <= MAX_ROWS as u64),
            "_source" => {
                value.is_boolean()
                    || value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
            }
            "sort" => value.as_array().is_some_and(|items| {
                items.len() <= 4
                    && items.iter().all(|item| {
                        item.as_object().is_some_and(|sort| {
                            sort.len() == 1
                                && sort.iter().all(|(key, order)| {
                                    safe_segment(key)
                                        && !key.starts_with('_')
                                        && matches!(order.as_str(), Some("asc" | "desc"))
                                })
                        })
                    })
            }),
            _ => false,
        };
        ensure!(allowed, "Unsupported search option, query or page size");
    }
    let size = options
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or(SEARCH_SIZE);
    let offset = options.get("from").and_then(Value::as_u64).unwrap_or(0);
    ensure!(
        offset.saturating_add(size) <= MAX_WINDOW,
        "Elasticsearch result window exceeds 10000"
    );
    options.insert("size".into(), size.into());
    options.insert("timeout".into(), "8s".into());
    options.insert("seq_no_primary_term".into(), true.into());
    Ok(Request {
        method: Method::POST,
        path: format!("/{index}/_search"),
        body: Some(serde_json::to_string(&body)?),
        risk: Risk::Read,
    })
}

fn valid_mapping(value: &Value) -> bool {
    value.as_object().is_some_and(|mapping| mapping.len() == 1)
        && value
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|fields| {
                !fields.is_empty()
                    && fields.len() <= 100
                    && fields.iter().all(|(name, definition)| {
                        safe_segment(name)
                            && !name.starts_with('_')
                            && definition
                                .as_object()
                                .is_some_and(|object| object.len() == 1)
                            && matches!(
                                definition.get("type").and_then(Value::as_str),
                                Some(
                                    "text"
                                        | "keyword"
                                        | "integer"
                                        | "long"
                                        | "double"
                                        | "float"
                                        | "date"
                                        | "boolean"
                                        | "ip"
                                )
                            )
                    })
            })
}

fn versioned_id(segment: &str) -> Result<bool> {
    let (id, version) = segment
        .split_once('?')
        .map_or((segment, None), |(id, version)| (id, Some(version)));
    ensure!(
        safe_segment(id) && id.len() <= 512,
        "Invalid Elasticsearch document ID"
    );
    let Some(version) = version else {
        return Ok(false);
    };
    let valid = version
        .strip_prefix("if_seq_no=")
        .and_then(|values| values.split_once("&if_primary_term="))
        .is_some_and(|(sequence, term)| {
            sequence.parse::<u64>().is_ok() && term.parse::<u64>().is_ok_and(|term| term > 0)
        });
    ensure!(valid, "Use if_seq_no and if_primary_term from the document");
    Ok(true)
}

fn parse(selected: &str, input: &str) -> Result<Request> {
    ensure!(input.len() <= MAX_CELL, "Elasticsearch request is too long");
    let (line, raw) = input.trim().split_once('\n').unwrap_or((input.trim(), ""));
    let mut tokens = line.split_whitespace();
    let (Some(method), Some(path), None) = (tokens.next(), tokens.next(), tokens.next()) else {
        bail!("Expected METHOD /path followed by optional JSON on the next line");
    };
    let method = method.to_ascii_uppercase();
    let parts = path.split('/').collect::<Vec<_>>();
    let body = if raw.trim().is_empty() {
        None
    } else {
        let value =
            serde_json::from_str::<Value>(raw).map_err(|_| anyhow::anyhow!("Invalid JSON body"))?;
        ensure!(value.is_object(), "Expected a JSON object");
        Some(value)
    };
    if method == "GET" && body.is_none() && matches!(path, "/" | "/_cluster/health") {
        return Ok(Request::get(path, Risk::Metadata));
    }
    let ["", index, rest @ ..] = parts.as_slice() else {
        bail!("Specify an index path")
    };
    check_index(selected, index)?;
    match (method.as_str(), rest, body) {
        ("GET", ["_mapping" | "_alias"], None) => Ok(Request::get(path, Risk::Metadata)),
        ("POST" | "GET", ["_search"], body) => search(index, body.unwrap_or_else(|| json!({}))),
        ("GET", ["_doc", id], None) if !versioned_id(id)? => Ok(Request::get(path, Risk::Read)),
        ("PUT", ["_doc", id], Some(_)) => {
            // New documents must not silently overwrite existing data. Updates require a CAS token.
            let path = if versioned_id(id)? {
                path.to_owned()
            } else {
                format!("{path}?op_type=create")
            };
            Ok(Request {
                method: Method::PUT,
                path,
                body: Some(raw.to_owned()),
                risk: Risk::Write,
            })
        }
        ("DELETE", ["_doc", id], None) if versioned_id(id)? => Ok(Request {
            method: Method::DELETE,
            path: path.into(),
            body: None,
            risk: Risk::Write,
        }),
        ("PUT", [] | ["_mapping"], body) => {
            let body = body.unwrap_or_else(|| json!({}));
            let allowed = if rest.is_empty() {
                body.as_object().is_some_and(|object| {
                    object.is_empty()
                        || object.len() == 1 && object.get("mappings").is_some_and(valid_mapping)
                })
            } else {
                valid_mapping(&body)
            };
            ensure!(allowed, "Only simple field mappings are supported");
            Ok(Request {
                method: Method::PUT,
                path: path.into(),
                body: Some(serde_json::to_string(&body)?),
                risk: Risk::Schema,
            })
        }
        _ => bail!(
            "Unsupported Elasticsearch operation. Updates and deletes require the document version"
        ),
    }
}

fn request(source: &Source, op: &Operation) -> Result<Request> {
    let selected = source.database.as_str();
    ensure!(
        selected.is_empty() || valid_index(selected),
        "Invalid Elasticsearch index"
    );
    match op {
        Operation::Routines
        | Operation::RoutineSignature { .. }
        | Operation::TableDesign(_)
        | Operation::CallRoutine(_)
        | Operation::Routine(_)
        | Operation::RoutineUses(_)
        | Operation::Edit { .. }
        | Operation::EditBatch(_)
        | Operation::SearchObjects { .. } => {
            bail!("Unsupported row edit")
        }
        Operation::Test => Ok(Request::get("/", Risk::Metadata)),
        Operation::Catalog { .. } | Operation::Search { .. } => {
            let scope = if selected.is_empty() {
                String::new()
            } else {
                format!("/{selected}")
            };
            Ok(Request::get(
                format!(
                    "/_cat/indices{scope}?format=json&h=index,health,status,docs.count,store.size&s=index"
                ),
                Risk::Metadata,
            ))
        }
        Operation::Describe(index) => {
            check_index(selected, index)?;
            Ok(Request::get(format!("/{index}/_mapping"), Risk::Metadata))
        }
        Operation::Browse { object, offset } => {
            check_index(selected, object)?;
            search(object, json!({"from":offset}))
        }
        Operation::Query(input) => parse(selected, input),
    }
}

pub(super) fn classify(source: &Source, op: &Operation) -> Result<Risk> {
    Ok(request(source, op)?.risk)
}

async fn client(source: &Source) -> Result<Client> {
    let mut client = Client::builder()
        .no_proxy()
        .redirect_policy(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12));
    if let Some(pem) = source.ca_pem().await? {
        for certificate in reqwest::Certificate::from_pem_bundle(&pem)? {
            client = client.add_root_certificate(certificate);
        }
    }
    Ok(client.build()?)
}

async fn send(
    client: &Client,
    source: &Source,
    secret: &str,
    request: Request,
    limit: usize,
) -> Result<Vec<u8>> {
    let scheme = if source.tls == crate::TlsMode::VerifyIdentity {
        "https"
    } else {
        "http"
    };
    let url = format!("{scheme}://{}:{}{}", source.host, source.port, request.path);
    let mut builder = client.request(request.method, url);
    if !source.user.is_empty() {
        builder = builder.basic_auth(&source.user, Some(secret));
    } else if !secret.is_empty() {
        let mut value = HeaderValue::from_str(&format!("ApiKey {secret}"))?;
        value.set_sensitive(true);
        builder = builder.header(AUTHORIZATION, value);
    }
    if let Some(body) = request.body {
        builder = builder.header(CONTENT_TYPE, "application/json").body(body);
    }
    let mut response = builder.send().await?;
    ensure!(
        response.status().is_success(),
        "Elasticsearch returned {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            if limit > MAX_BYTES {
                bail!(crate::sql::export::Rejected(
                    "Elasticsearch export response exceeds 8 MiB"
                ));
            }
            bail!("Elasticsearch response too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn catalog(bytes: &[u8], filter: &str, cursor: u64, selected: &str) -> Result<Page> {
    let indices: Vec<Value> = serde_json::from_slice(bytes)?;
    let mut page = Page::new(&["Index", "Type", "Health", "Status", "Documents", "Size"]);
    let mut offset = 0;
    for item in indices {
        let Some(index) = item.get("index").and_then(Value::as_str) else {
            continue;
        };
        if !valid_index(index)
            || !index.contains(filter)
            || (!selected.is_empty() && selected != index)
        {
            continue;
        }
        if offset >= cursor {
            if page.rows.len() == MAX_ROWS {
                page.next = Some(offset);
                break;
            }
            let mut row = vec![Some(index.to_owned()), Some("index".to_owned())];
            for name in ["health", "status", "docs.count", "store.size"] {
                row.push(item.get(name).and_then(Value::as_str).map(str::to_owned));
            }
            if !page.push(row) {
                break;
            }
        }
        offset += 1;
    }
    Ok(page)
}

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "_index")]
    index: Option<String>,
    #[serde(rename = "_id")]
    id: String,
    #[serde(rename = "_seq_no")]
    sequence: Option<u64>,
    #[serde(rename = "_primary_term")]
    term: Option<u64>,
    #[serde(rename = "_source")]
    source: Option<Box<RawValue>>,
}

fn documents(bytes: &[u8], offset: Option<u64>) -> Result<Page> {
    #[derive(Deserialize)]
    struct Hits {
        total: Value,
        hits: Vec<Document>,
    }
    #[derive(Deserialize)]
    struct SearchResult {
        hits: Hits,
        took: u64,
        timed_out: bool,
        terminated_early: Option<bool>,
        #[serde(rename = "_shards")]
        shards: Value,
    }
    let mut page = Page::new(&["_id", "_seq_no", "_primary_term", "_source"]);
    let documents = if let Some(start) = offset {
        let result: SearchResult = serde_json::from_slice(bytes)?;
        let shards = result.shards.get("total").and_then(Value::as_u64);
        ensure!(
            !result.timed_out
                && result.terminated_early != Some(true)
                && shards.is_some_and(|count| count > 0)
                && shards == result.shards.get("successful").and_then(Value::as_u64)
                && result.shards.get("failed").and_then(Value::as_u64) == Some(0),
            "Incomplete search results"
        );
        let total = result
            .hits
            .total
            .get("value")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("Incomplete search results"))?;
        let lower_bound = match result.hits.total.get("relation").and_then(Value::as_str) {
            Some("gte") => true,
            Some("eq") => false,
            _ => bail!("Incomplete search results"),
        };
        let relation = if lower_bound { "≥" } else { "" };
        let hits = &result.hits.hits;
        let index = hits
            .first()
            .and_then(|hit| hit.index.clone())
            .filter(|index| hits.iter().all(|hit| hit.index.as_ref() == Some(index)));
        page.elastic = Some(discover::Summary::Search {
            index,
            total,
            lower_bound,
            took_ms: result.took,
        });
        if let Some(label) = page.columns.last_mut() {
            *label = format!("_source · {} ms · {relation}{total} hits", result.took);
        }
        let next = start + result.hits.hits.len() as u64;
        if next < total && next > start && next + SEARCH_SIZE <= MAX_WINDOW {
            page.next = Some(next);
        }
        result.hits.hits
    } else {
        vec![serde_json::from_slice::<Document>(bytes)?]
    };
    for document in documents {
        let row = vec![
            Some(document.id),
            document.sequence.map(|value| value.to_string()),
            document.term.map(|value| value.to_string()),
            document.source.map(|source| source.get().to_owned()),
        ];
        if !page.push(row) {
            break;
        }
    }
    Ok(page)
}

#[cfg(test)]
async fn execute(source: &Source, secret: &str, op: &Operation, risk: Risk) -> Result<Page> {
    execute_checked(source, secret, op, risk, None).await
}

pub(super) async fn execute_checked(
    source: &Source,
    secret: &str,
    op: &Operation,
    risk: Risk,
    shared: Option<&crate::Session>,
) -> Result<Page> {
    let request = request(source, op)?;
    ensure!(request.risk == risk, "Elasticsearch operation changed");
    let search = request.path.ends_with("/_search") && request.method == Method::POST;
    let route = crate::transport::open(source).await?;
    let client = client(&route.source).await?;
    ensure!(
        shared.is_none_or(crate::Session::target_is_current),
        "Database session closed"
    );
    let bytes = send(&client, &route.source, secret, request, MAX_BYTES).await?;
    match op {
        Operation::Catalog { filter, cursor } | Operation::Search { filter, cursor, .. } => {
            catalog(&bytes, filter, *cursor, &source.database)
        }
        Operation::Browse { offset, .. } => documents(&bytes, Some(*offset)),
        Operation::Query(_) if search => {
            let mut page = documents(&bytes, Some(0))?;
            // A console search must preserve the original query when paging with "from".
            page.next = None;
            Ok(page)
        }
        Operation::Query(_) if risk == Risk::Read => documents(&bytes, None),
        _ => {
            let object = serde_json::from_slice::<Value>(&bytes)?;
            let mut page = Page::new(&["Property", "JSON"]);
            if let Operation::Describe(index) = op {
                page.elastic = discover::mapping(index, &object);
            }
            for (name, value) in object
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("Invalid Elasticsearch response"))?
            {
                if !page.push(vec![
                    Some(name.clone()),
                    Some(serde_json::to_string_pretty(value)?),
                ]) {
                    break;
                }
            }
            if risk.changes() {
                page.affected = 1;
            }
            Ok(page)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_http_paths_bodies_and_indices() -> Result<()> {
        for text in [
            "GET /_security/user",
            "DELETE /books",
            "GET /books/../_cluster/health",
            "GET /books/_doc/%2f",
            "GET /books/_doc/1?pretty=true",
            "GET /books/_doc/1\n{}",
            "GET /other/_mapping",
            "GET //host/books/_mapping",
            "GET /_all/_mapping",
            "POST /books/_search\n{\"size\":201}",
            "GET /books/_search\n{\"query\":{\"script\":{}}}",
            "GET /books/_search\n{\"query\":{\"bool\":{\"must\":[{\"script\":{}}]}}}",
            "POST /books/_search\n{\"runtime_mappings\":{}}",
            "POST /books/_delete_by_query\n{}",
            "DELETE /books/_doc/1",
            "PUT /books/_mapping\n{\"properties\":{\"title\":{\"type\":\"text\",\"script\":\"x\"}}}",
        ] {
            assert!(parse("books", text).is_err(), "{text}");
        }
        assert_eq!(
            parse(
                "books",
                "POST /books/_search\n{\"query\":{\"match_all\":{}}}"
            )?
            .risk,
            Risk::Read
        );
        assert_eq!(parse("", "PUT /books\n{}")?.risk, Risk::Schema);
        assert_eq!(
            parse("", "PUT /books/_doc/1\n{\"name\":\"title\"}")?.path,
            "/books/_doc/1?op_type=create"
        );
        assert_eq!(
            parse("", "DELETE /books/_doc/1?if_seq_no=2&if_primary_term=1")?.risk,
            Risk::Write
        );
        Ok(())
    }

    #[test]
    fn rejects_incomplete_search_metadata() {
        for mut result in [
            json!({"terminated_early":true}),
            json!({"_shards":{"total":2,"successful":1,"failed":0}}),
            json!({"hits":{"total":{"relation":"eq"},"hits":[]}}),
            json!({"hits":{"total":{"value":1,"relation":"unknown"},"hits":[]}}),
        ] {
            result["took"] = json!(2);
            result["timed_out"] = json!(false);
            if result.get("_shards").is_none() {
                result["_shards"] = json!({"total":1,"successful":1,"failed":0});
            }
            if result.get("hits").is_none() {
                result["hits"] = json!({"total":{"value":0,"relation":"eq"},"hits":[]});
            }
            assert!(documents(result.to_string().as_bytes(), Some(0)).is_err());
        }
    }

    #[test]
    fn preserves_document_precision() -> Result<()> {
        let source = r#"{"_id":"1","_seq_no":2,"_primary_term":1,"_source":{"amount":123456789012345678.9012}}"#;
        let page = documents(source.as_bytes(), None)?;
        assert_eq!(
            page.rows
                .first()
                .and_then(|row| row.last())
                .and_then(Option::as_deref),
            Some(r#"{"amount":123456789012345678.9012}"#)
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Elasticsearch fixture"]
    async fn live_elasticsearch_mapping_and_optimistic_updates() -> Result<()> {
        let index = format!("luma-{}", uuid::Uuid::new_v4());
        let source = Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            engine: crate::Engine::Elasticsearch,
            host: "127.0.0.1".into(),
            port: std::env::var("LUMA_DATABASE_TEST_ELASTICSEARCH_PORT")?.parse()?,
            user: "elastic".into(),
            database: index.clone(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        let password = zeroize::Zeroizing::new(std::env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        assert!(
            execute(&source, "invalid", &Operation::Test, Risk::Metadata)
                .await
                .is_err()
        );
        let query = async |input: String, risk| {
            execute(&source, &password, &Operation::Query(input), risk).await
        };
        query(format!("PUT /{index}"), Risk::Schema).await?;
        let mapping = json!({"properties":{"title":{"type":"keyword"}}});
        query(format!("PUT /{index}/_mapping\n{mapping}"), Risk::Schema).await?;
        let info = execute(
            &source,
            &password,
            &Operation::Describe(index.clone()),
            Risk::Metadata,
        )
        .await?;
        assert!(
            info.rows
                .iter()
                .flatten()
                .flatten()
                .any(|value| value.contains("keyword"))
        );
        let catalog = execute(
            &source,
            &password,
            &Operation::Catalog {
                filter: index.clone(),
                cursor: 0,
            },
            Risk::Metadata,
        )
        .await?;
        assert_eq!(catalog.rows.len(), 1);
        let path = format!("/{index}/_doc/first");
        let document = json!({"title":"first"});
        query(format!("PUT {path}\n{document}"), Risk::Write).await?;
        let version = async || -> Result<String> {
            let document = query(format!("GET {path}"), Risk::Read).await?;
            let [row] = document.rows.as_slice() else {
                bail!("Missing document")
            };
            let [_, Some(sequence), Some(term), _] = row.as_slice() else {
                bail!("Missing version")
            };
            Ok(format!(
                "{path}?if_seq_no={sequence}&if_primary_term={term}"
            ))
        };
        let previous = version().await?;
        let update = json!({"title":"changed"});
        query(format!("PUT {previous}\n{update}"), Risk::Write).await?;
        assert!(
            query(format!("DELETE {previous}"), Risk::Write)
                .await
                .is_err()
        );
        let current = version().await?;
        assert_ne!(previous, current);
        let mut visible = false;
        // Search refresh is asynchronous. Repeat the read only, never the write.
        for _ in 0..30 {
            let page = execute(
                &source,
                &password,
                &Operation::Browse {
                    object: index.clone(),
                    offset: 0,
                },
                Risk::Read,
            )
            .await?;
            if page
                .rows
                .iter()
                .flatten()
                .flatten()
                .any(|value| value.contains("changed"))
            {
                visible = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(visible);
        query(format!("DELETE {current}"), Risk::Write).await?;
        Ok(())
    }
}
