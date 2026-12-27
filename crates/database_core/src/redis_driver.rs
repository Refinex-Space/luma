mod export;
pub mod key;
pub(crate) use export::stream_export;

use crate::{MAX_CELL, MAX_ROWS, Operation, Page, Risk, Source};
use anyhow::{Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use redis::{
    AsyncConnectionConfig, ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo, Value,
    aio::MultiplexedConnection, cmd,
};
use regex::{Regex, RegexBuilder};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const SCAN_SIZE: usize = 100;
const SEARCH_SCANS: usize = 20;
const SEARCH_BUDGET: Duration = Duration::from_millis(250);

fn arguments(mut input: &str) -> Result<Vec<String>> {
    ensure!(input.len() <= MAX_CELL, "Redis command is too long");
    let mut parts = Vec::new();
    input = input.trim();
    ensure!(
        !input.contains(['\r', '\n']),
        "Run one Redis command at a time"
    );
    while !input.is_empty() {
        ensure!(parts.len() < 20, "Too many Redis arguments");
        if input.starts_with('"') {
            let mut decoder = serde_json::Deserializer::from_str(input).into_iter::<String>();
            let Some(Ok(value)) = decoder.next() else {
                bail!("Expected a JSON string");
            };
            input = &input[decoder.byte_offset()..];
            ensure!(
                input.is_empty() || input.starts_with(char::is_whitespace),
                "Separate Redis arguments with spaces"
            );
            parts.push(value);
        } else {
            let (value, rest) =
                input.split_at(input.find(char::is_whitespace).unwrap_or(input.len()));
            ensure!(
                !value.contains(['"', ';', '\'']),
                "Use JSON double quotes for Redis strings"
            );
            parts.push(value.to_owned());
            input = rest;
        }
        input = input.trim_start();
    }
    if let Some(command) = parts.first_mut() {
        command.make_ascii_uppercase();
    }
    Ok(parts)
}

fn bounded_number(input: &str, limit: usize) -> bool {
    input
        .parse::<usize>()
        .is_ok_and(|value| value > 0 && value <= limit)
}

fn scan_options(options: &[&str]) -> bool {
    match options {
        [] => true,
        [option, count] if option.eq_ignore_ascii_case("count") => bounded_number(count, MAX_ROWS),
        [option, pattern, rest @ ..] if option.eq_ignore_ascii_case("match") => {
            pattern.len() <= 256
                && rest.len() <= 2
                && (rest.is_empty()
                    || rest
                        .first()
                        .is_some_and(|word| word.eq_ignore_ascii_case("count"))
                        && scan_options(rest))
        }
        _ => false,
    }
}

fn valid_range(first: &str, last: &str, max: usize) -> bool {
    let (Ok(first), Ok(last)) = (first.parse::<u64>(), last.parse::<u64>()) else {
        return false;
    };
    first <= last && last - first < max as u64 && last <= i64::MAX as u64
}

fn command_risk(args: &[String]) -> Result<Risk> {
    let parts = args.iter().map(String::as_str).collect::<Vec<_>>();
    match parts.as_slice() {
        ["PING"] | ["DBSIZE"] => Ok(Risk::Metadata),
        ["INFO", section] if section.eq_ignore_ascii_case("server") => Ok(Risk::Metadata),
        [
            "GET" | "TYPE" | "TTL" | "PTTL" | "EXISTS" | "STRLEN" | "HLEN" | "LLEN" | "SCARD"
            | "ZCARD" | "XLEN",
            _,
        ]
        | ["HGET" | "ZSCORE" | "SISMEMBER", _, _] => Ok(Risk::Read),
        ["SCAN", cursor, options @ ..] | ["HSCAN" | "SSCAN" | "ZSCAN", _, cursor, options @ ..]
            if cursor.parse::<u64>().is_ok() && scan_options(options) =>
        {
            Ok(Risk::Read)
        }
        ["LRANGE" | "ZRANGE", _, first, last] if valid_range(first, last, MAX_ROWS) => {
            Ok(Risk::Read)
        }
        ["ZRANGE", _, first, last, flag]
            if flag.eq_ignore_ascii_case("withscores") && valid_range(first, last, MAX_ROWS) =>
        {
            Ok(Risk::Read)
        }
        ["GETRANGE", _, first, last] if valid_range(first, last, MAX_CELL) => Ok(Risk::Read),
        ["XRANGE", _, _, _, flag, count]
            if flag.eq_ignore_ascii_case("count") && bounded_number(count, MAX_ROWS) =>
        {
            Ok(Risk::Read)
        }
        [
            "SET" | "RENAMENX" | "LPUSH" | "RPUSH" | "SADD" | "SREM" | "ZREM" | "HDEL" | "XDEL",
            _,
            _,
        ]
        | ["HSET" | "LSET" | "ZADD", _, _, _]
        | ["DEL" | "UNLINK" | "PERSIST", _] => Ok(Risk::Write),
        ["SET", _, _, expiry, seconds]
            if expiry.eq_ignore_ascii_case("ex") && bounded_number(seconds, i32::MAX as usize) =>
        {
            Ok(Risk::Write)
        }
        ["EXPIRE", _, seconds] if bounded_number(seconds, i32::MAX as usize) => Ok(Risk::Write),
        ["XADD", _, "*", fields @ ..] if !fields.is_empty() && fields.len().is_multiple_of(2) => {
            Ok(Risk::Write)
        }
        _ => bail!("Unsupported Redis command or range. Use SCAN or a bounded read"),
    }
}

fn valid_key(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && !name.contains(char::is_control)
}

pub(super) fn classify(source: &Source, op: &Operation) -> Result<Risk> {
    checked_operation(source, op).map(|(risk, _)| risk)
}

fn checked_operation(source: &Source, op: &Operation) -> Result<(Risk, Option<Regex>)> {
    ensure!(
        source.database.is_empty() || source.database.parse::<u32>().is_ok(),
        "Specify a Redis database number"
    );
    let mut expression = None;
    let risk = match op {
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
        Operation::Test => Risk::Metadata,
        Operation::Catalog { filter, .. } | Operation::Search { filter, .. } => {
            ensure!(filter.len() <= 256, "Redis pattern is too long");
            if matches!(op, Operation::Search { regex: true, .. }) {
                expression = Some(
                    RegexBuilder::new(filter)
                        .nest_limit(32)
                        .size_limit(1024 * 1024)
                        .dfa_size_limit(1024 * 1024)
                        .build()
                        .map_err(|_| {
                            anyhow::anyhow!("Invalid or overly complex Redis regular expression")
                        })?,
                );
            }
            Risk::Read
        }
        Operation::Describe(name) | Operation::Browse { object: name, .. } => {
            ensure!(valid_key(name), "Unsupported Redis key");
            Risk::Read
        }
        Operation::Query(input) => command_risk(&arguments(input)?)?,
    };
    Ok((risk, expression))
}

async fn connect(source: &Source, secret: &str) -> Result<MultiplexedConnection> {
    connect_endpoint(source, secret, None).await
}

async fn connect_endpoint(
    source: &Source,
    secret: &str,
    socket: Option<&std::path::Path>,
) -> Result<MultiplexedConnection> {
    let addr = if let Some(_path) = socket {
        #[cfg(unix)]
        {
            ConnectionAddr::Unix(_path.to_owned())
        }
        #[cfg(not(unix))]
        {
            bail!("SSH unavailable on this platform");
        }
    } else if source.tls == crate::TlsMode::VerifyIdentity {
        ConnectionAddr::TcpTls {
            host: source.host.clone(),
            port: source.port,
            insecure: false,
            tls_params: None,
        }
    } else {
        ConnectionAddr::Tcp(source.host.clone(), source.port)
    };
    let mut settings = RedisConnectionInfo::default()
        .set_skip_set_lib_name()
        .set_protocol(redis::ProtocolVersion::RESP2)
        .set_db(if source.database.is_empty() {
            0
        } else {
            source.database.parse()?
        });
    if !source.user.is_empty() {
        settings = settings.set_username(&source.user);
    }
    if !secret.is_empty() {
        settings = settings.set_password(secret);
    }
    let config = AsyncConnectionConfig::new()
        .set_connection_timeout(Some(Duration::from_secs(5)))
        .set_response_timeout(Some(Duration::from_secs(10)));
    let info = addr.into_connection_info()?.set_redis_settings(settings);
    let client = if let Some(pem) = source.ca_pem().await? {
        redis::Client::build_with_tls(
            info,
            redis::TlsCertificates {
                client_tls: None,
                root_cert: Some(pem),
            },
        )?
    } else {
        redis::Client::open(info)?
    };
    Ok(client
        .get_multiplexed_async_connection_with_config(&config)
        .await?)
}

async fn catalog(
    connection: &mut impl redis::aio::ConnectionLike,
    filter: &str,
    mut cursor: u64,
    search: bool,
    expression: Option<&Regex>,
) -> Result<Page> {
    let pattern = (expression.is_none() && !filter.is_empty()).then(|| {
        if filter.contains(['*', '?', '[']) {
            filter.to_owned()
        } else {
            format!("*{filter}*")
        }
    });
    let mut page = Page::new(&["Key", "Type", "TTL (s)"]);
    let start = Instant::now();
    let limit = if search { SEARCH_SCANS } else { 1 };
    let mut count = SCAN_SIZE;
    for round in 1..=limit {
        let mut query = cmd("SCAN");
        query.arg(cursor);
        if let Some(pattern) = &pattern {
            query.arg("MATCH").arg(pattern);
        }
        let (next, keys): (u64, Vec<Vec<u8>>) = query
            .arg("COUNT")
            .arg(count)
            .query_async(connection)
            .await?;
        // COUNT is a hint. Retry oversized batches at the same cursor before advancing.
        if keys.len() > MAX_ROWS && count > 1 && round < limit && start.elapsed() < SEARCH_BUDGET {
            count /= 2;
            continue;
        }
        page.next = (next != 0).then_some(next);
        key_metadata(connection, &keys, expression, &mut page).await?;
        if !page.rows.is_empty() || next == 0 || start.elapsed() >= SEARCH_BUDGET {
            break;
        }
        cursor = next;
    }
    Ok(page)
}

async fn key_metadata(
    connection: &mut impl redis::aio::ConnectionLike,
    keys: &[Vec<u8>],
    expression: Option<&Regex>,
    page: &mut Page,
) -> Result<()> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut metadata = redis::pipe();
    for key in keys {
        let Some(name) = std::str::from_utf8(key).ok().filter(|name| valid_key(name)) else {
            page.truncated = true;
            continue;
        };
        if expression.is_some_and(|pattern| !pattern.is_match(name)) || !seen.insert(name) {
            continue;
        }
        if names.len() >= MAX_ROWS {
            page.truncated = true;
            break;
        }
        metadata.cmd("TYPE").arg(name).cmd("TTL").arg(name);
        names.push(name);
    }
    if !names.is_empty() {
        let info: Vec<Value> = metadata.query_async(connection).await?;
        ensure!(info.len() == names.len() * 2, "Incomplete Redis row");
        for (name, fields) in names.into_iter().zip(info.chunks_exact(2)) {
            let [Value::SimpleString(kind), Value::Int(ttl)] = fields else {
                bail!("Unexpected Redis response");
            };
            if *ttl != -2
                && !page.push(vec![
                    Some(name.to_owned()),
                    Some(kind.clone()),
                    Some(ttl.to_string()),
                ])
            {
                break;
            }
        }
    }
    Ok(())
}

fn cell(value: &Value, truncated: &mut bool) -> Result<Option<String>> {
    Ok(match value {
        Value::Nil => None,
        Value::Int(value) => Some(value.to_string()),
        Value::SimpleString(text) => Some(text.clone()),
        Value::Okay => Some("OK".into()),
        Value::BulkString(bytes) => {
            let limit = bytes.len().min(MAX_CELL);
            *truncated |= limit < bytes.len();
            let bytes = &bytes[..limit];
            Some(match std::str::from_utf8(bytes) {
                Ok(value) => value.to_owned(),
                Err(_) => format!("base64:{}", STANDARD.encode(bytes)),
            })
        }
        _ => bail!("Unexpected Redis response"),
    })
}

fn binary(value: &Value) -> bool {
    matches!(value, Value::BulkString(bytes) if std::str::from_utf8(bytes).is_err())
}

fn tabulate(names: &[&str], values: &[Value]) -> Result<Page> {
    let mut page = Page::new(names);
    for fields in values.chunks(names.len()) {
        ensure!(fields.len() == names.len(), "Incomplete Redis row");
        let row = fields
            .iter()
            .map(|entry| cell(entry, &mut page.truncated))
            .collect::<Result<Vec<_>>>()?;
        if !page.push(row) {
            break;
        }
        page.binary_cells.push(fields.iter().map(binary).collect());
    }
    Ok(page)
}

fn stream_rows(entries: &[Value]) -> Result<Page> {
    let mut page = Page::new(&["ID", "Field", "Value"]);
    for entry in entries {
        let Value::Array(parts) = entry else {
            bail!("Invalid stream entry")
        };
        let [id, Value::Array(fields)] = parts.as_slice() else {
            bail!("Invalid stream fields")
        };
        for pair in fields.chunks_exact(2) {
            let mut row = vec![cell(id, &mut page.truncated)?];
            for value in pair {
                row.push(cell(value, &mut page.truncated)?);
            }
            if !page.push(row) {
                return Ok(page);
            }
            page.binary_cells
                .push(std::iter::once(id).chain(pair).map(binary).collect());
        }
    }
    Ok(page)
}

async fn run_command(connection: &mut MultiplexedConnection, args: &[String]) -> Result<Page> {
    let Some((name, arguments)) = args.split_first() else {
        bail!("Missing Redis command")
    };
    let mut query = cmd(name);
    query.arg(arguments);
    if name == "GET" {
        let Some(key) = arguments.first() else {
            bail!("Missing Redis key")
        };
        // GET can materialize a 512 MiB string. Distinguish a missing key from an empty string.
        let (exists, value): (bool, Value) = redis::pipe()
            .cmd("EXISTS")
            .arg(key)
            .cmd("GETRANGE")
            .arg(key)
            .arg(0)
            .arg(MAX_CELL)
            .query_async(connection)
            .await?;
        return tabulate(&["Value"], &[if exists { value } else { Value::Nil }]);
    }
    let value: Value = query.query_async(connection).await?;
    match (name.as_str(), &value) {
        ("INFO", Value::BulkString(bytes)) => {
            let mut page = Page::new(&["Property", "Value"]);
            for line in std::str::from_utf8(bytes)?.lines() {
                if let Some((key, value)) = line.split_once(':')
                    && matches!(
                        key,
                        "redis_version"
                            | "redis_mode"
                            | "os"
                            | "arch_bits"
                            | "uptime_in_seconds"
                            | "tcp_port"
                    )
                {
                    page.push(vec![Some(key.to_owned()), Some(value.to_owned())]);
                }
            }
            Ok(page)
        }
        ("SCAN" | "HSCAN" | "SSCAN" | "ZSCAN", Value::Array(response)) => {
            let [Value::BulkString(cursor), Value::Array(entries)] = response.as_slice() else {
                bail!("Invalid scan response")
            };
            let next = std::str::from_utf8(cursor)?.parse::<u64>()?;
            let names: &[&str] = match name.as_str() {
                "HSCAN" => &["Field", "Value"],
                "ZSCAN" => &["Member", "Score"],
                "SCAN" => &["Key"],
                _ => &["Member"],
            };
            let mut page = tabulate(names, entries)?;
            page.next = (next != 0).then_some(next);
            Ok(page)
        }
        ("XRANGE", Value::Array(entries)) => stream_rows(entries),
        ("ZRANGE", Value::Array(values))
            if arguments
                .last()
                .is_some_and(|flag| flag.eq_ignore_ascii_case("withscores")) =>
        {
            tabulate(&["Member", "Score"], values)
        }
        (_, Value::Array(values)) => tabulate(&["Value"], values),
        _ => tabulate(&["Value"], &[value]),
    }
}

fn length_command(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "hash" => "HLEN",
        "set" => "SCARD",
        "zset" => "ZCARD",
        "list" => "LLEN",
        "stream" => "XLEN",
        "string" => "STRLEN",
        "none" => bail!("Redis key no longer exists"),
        _ => bail!("Unsupported Redis type"),
    })
}

async fn browse(
    connection: &mut MultiplexedConnection,
    key: &str,
    start: Option<u64>,
) -> Result<Page> {
    let (kind, ttl): (String, i64) = redis::pipe()
        .cmd("TYPE")
        .arg(key)
        .cmd("TTL")
        .arg(key)
        .query_async(connection)
        .await?;
    let length: u64 = cmd(length_command(&kind)?)
        .arg(key)
        .query_async(connection)
        .await?;
    let Some(offset) = start else {
        let mut page = Page::new(&["Key", "Type", "TTL (s)", "Length"]);
        page.push(vec![
            Some(key.to_owned()),
            Some(kind),
            Some(ttl.to_string()),
            Some(length.to_string()),
        ]);
        return Ok(page);
    };
    let count = if kind == "string" {
        MAX_CELL
    } else {
        SCAN_SIZE
    };
    let end = offset.saturating_add(count as u64);
    let first = offset.to_string();
    let last = (end - 1).to_string();
    let count = count.to_string();
    let parts = match kind.as_str() {
        "hash" => vec!["HSCAN", key, &first, "COUNT", &count],
        "set" => vec!["SSCAN", key, &first, "COUNT", &count],
        "zset" => vec!["ZRANGE", key, &first, &last, "WITHSCORES"],
        "list" => vec!["LRANGE", key, &first, &last],
        "stream" => vec!["XRANGE", key, "-", "+", "COUNT", &count],
        _ => vec!["GETRANGE", key, &first, &last],
    };
    let args = parts.into_iter().map(str::to_owned).collect::<Vec<_>>();
    command_risk(&args)?;
    let mut page = run_command(connection, &args).await?;
    if matches!(kind.as_str(), "zset" | "list" | "string") && end < length {
        page.next = Some(end);
    } else if kind == "stream" && length > SCAN_SIZE as u64 {
        // Redis stream IDs are two u64s. A single numeric offset cannot identify the next entry.
        page.truncated = true;
    }
    page.redis_type = Some(kind);
    Ok(page)
}

fn slot(key: &str) -> u16 {
    let tag = key
        .split_once('{')
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(tag, _)| tag)
        .filter(|tag| !tag.is_empty())
        .unwrap_or(key);
    crc::Crc::<u16>::new(&crc::CRC_16_XMODEM).checksum(tag.as_bytes()) % 16384
}

async fn cluster_connection(
    source: &Source,
    secret: &str,
    op: &Operation,
) -> Result<MultiplexedConnection> {
    let mut seed = connect(source, secret).await?;
    let slots: Vec<Value> = cmd("CLUSTER").arg("SLOTS").query_async(&mut seed).await?;
    let nodes = source.route.nodes(source)?;
    let target = match op {
        Operation::Describe(name) | Operation::Browse { object: name, .. } => Some(slot(name)),
        Operation::Query(text) => {
            let args = arguments(text)?;
            match args.first().map(String::as_str) {
                Some("PING" | "INFO" | "DBSIZE" | "SCAN") => None,
                _ => args.get(1).map(|key| slot(key)),
            }
        }
        _ => None,
    };
    let mut selected = None;
    let mut masters = std::collections::BTreeSet::new();
    for range in &slots {
        let Value::Array(range) = range else {
            bail!("Invalid Redis Cluster topology")
        };
        let [Value::Int(start), Value::Int(end), Value::Array(master), ..] = range.as_slice()
        else {
            bail!("Invalid Redis Cluster range")
        };
        let [Value::BulkString(host), Value::Int(port), ..] = master.as_slice() else {
            bail!("Invalid Redis Cluster node")
        };
        let host = std::str::from_utf8(host)?;
        // Never forward credentials to an address supplied solely by a server redirect.
        let index = nodes
            .iter()
            .position(|(allowed, num)| allowed == host && i64::from(*num) == *port)
            .ok_or_else(|| anyhow::anyhow!("Unlisted Redis primary"))?;
        masters.insert(index);
        if target.is_some_and(|key| (*start..=*end).contains(&i64::from(key))) {
            selected = Some(index);
        }
    }
    ensure!(
        masters.len() == nodes.len(),
        "List every Redis primary exactly once"
    );
    let index = match op {
        Operation::Catalog { cursor, .. } | Operation::Search { cursor, .. } => {
            usize::try_from(cursor & 31)?
        }
        _ if target.is_none() => 0,
        _ => selected.ok_or_else(|| anyhow::anyhow!("Redis slot unavailable"))?,
    };
    if index == 0 {
        return Ok(seed);
    }
    let (host, port) = nodes
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("Invalid Redis node cursor"))?;
    let mut node = source.clone();
    node.host = host.clone();
    node.port = *port;
    connect(&node, secret).await
}

async fn open_connection(
    source: &Source,
    secret: &str,
    operation: &Operation,
) -> Result<(crate::transport::Endpoint, MultiplexedConnection)> {
    let route = crate::transport::open(source).await?;
    let connection = if matches!(&source.route, crate::Route::Cluster { .. }) {
        cluster_connection(source, secret, operation).await?
    } else {
        connect_endpoint(&route.source, secret, route.socket()).await?
    };
    Ok((route, connection))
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
    let (checked, expression) = checked_operation(source, op)?;
    ensure!(checked == risk, "Redis operation changed");
    let cluster = matches!(&source.route, crate::Route::Cluster { .. });
    let (_route, mut connection) = open_connection(source, secret, op).await?;
    ensure!(
        shared.is_none_or(crate::Session::target_is_current),
        "Database session closed"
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
        Operation::Test => run_command(&mut connection, &["PING".into()]).await,
        Operation::Catalog { filter, cursor } | Operation::Search { filter, cursor, .. } => {
            let mut page = catalog(
                &mut connection,
                filter,
                if cluster { cursor >> 5 } else { *cursor },
                matches!(op, Operation::Search { .. }),
                expression.as_ref(),
            )
            .await?;
            if cluster {
                let node = cursor & 31;
                // Pack the primary index separately from the server cursor. Reject overflow instead of skipping keys.
                page.next = match page.next {
                    Some(next) if next <= u64::MAX >> 5 => Some((next << 5) | node),
                    Some(_) => bail!("Redis cursor is too large"),
                    None if node + 1 < source.route.nodes(source)?.len() as u64 => Some(node + 1),
                    None => None,
                };
            }
            Ok(page)
        }
        Operation::Describe(key) => browse(&mut connection, key, None).await,
        Operation::Browse { object, offset } => {
            browse(&mut connection, object, Some(*offset)).await
        }
        Operation::Query(text) => run_command(&mut connection, &arguments(text)?).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct ScanTrace {
        replies: std::collections::VecDeque<(u64, Vec<Vec<u8>>)>,
        commands: Vec<Vec<u8>>,
    }

    impl redis::aio::ConnectionLike for ScanTrace {
        fn req_packed_command<'a>(
            &'a mut self,
            command: &'a redis::Cmd,
        ) -> redis::RedisFuture<'a, Value> {
            self.commands.push(command.get_packed_command());
            let (next, names) = self.replies.pop_front().expect("unexpected SCAN call");
            Box::pin(async move {
                Ok(Value::Array(vec![
                    Value::BulkString(next.to_string().into_bytes()),
                    Value::Array(names.into_iter().map(Value::BulkString).collect()),
                ]))
            })
        }

        fn req_packed_commands<'a>(
            &'a mut self,
            pipeline: &'a redis::Pipeline,
            offset: usize,
            count: usize,
        ) -> redis::RedisFuture<'a, Vec<Value>> {
            assert_eq!(offset, 0);
            self.commands
                .extend(pipeline.cmd_iter().map(redis::Cmd::get_packed_command));
            Box::pin(async move {
                Ok((0..count)
                    .map(|index| {
                        if index % 2 == 0 {
                            Value::SimpleString("string".into())
                        } else {
                            Value::Int(-1)
                        }
                    })
                    .collect())
            })
        }

        fn get_db(&self) -> i64 {
            0
        }
    }

    #[tokio::test]
    async fn regex_scans_names_only_and_fetches_metadata_once_per_match() -> Result<()> {
        let source = redis_source(6379);
        let pattern = r"^tickets:\d+$";
        let operation = |filter: &str| Operation::Search {
            cursor: 0,
            filter: filter.into(),
            regex: true,
        };
        for invalid in ["[", "(?:a{1000}){1000}", &"a".repeat(257)] {
            assert!(source.risk(&operation(invalid)).is_err());
        }
        let (risk, expression) = checked_operation(&source, &operation(pattern))?;
        assert_eq!(risk, Risk::Read);
        let mut trace = ScanTrace::default();
        trace.replies.extend([
            (46, vec![b"tickets:other".to_vec()]),
            (21, vec![]),
            (
                89,
                vec![
                    vec![255],
                    b"tickets:1".to_vec(),
                    b"tickets:1".to_vec(),
                    b"unrelated".to_vec(),
                ],
            ),
        ]);
        let page = catalog(&mut trace, pattern, 0, true, expression.as_ref()).await?;
        assert_eq!(page.next, Some(89));
        assert!(page.truncated);
        assert_eq!(page.columns, ["Key", "Type", "TTL (s)"]);
        assert_eq!(
            page.rows,
            vec![vec![
                Some("tickets:1".into()),
                Some("string".into()),
                Some("-1".into())
            ]]
        );
        let mut expected: Vec<_> = [0, 46, 21]
            .into_iter()
            .map(|cursor| {
                cmd("SCAN")
                    .arg(cursor)
                    .arg("COUNT")
                    .arg(SCAN_SIZE)
                    .get_packed_command()
            })
            .collect();
        expected
            .extend(["TYPE", "TTL"].map(|name| cmd(name).arg("tickets:1").get_packed_command()));
        assert_eq!(trace.commands, expected);
        Ok(())
    }

    #[tokio::test]
    async fn oversized_search_retries_the_same_cursor_without_skipping_matches() -> Result<()> {
        let mut trace = ScanTrace::default();
        trace.replies.extend([
            (
                0,
                (0..=MAX_ROWS)
                    .map(|index| format!("ticket:{index}").into_bytes())
                    .collect(),
            ),
            (86, vec![b"ticket:0".to_vec()]),
        ]);
        let page = catalog(&mut trace, "ticket:*", 17, true, None).await?;
        assert_eq!(page.next, Some(86));
        assert!(!page.truncated);
        assert_eq!(page.rows.len(), 1);
        assert_eq!(
            trace.commands.get(1),
            Some(
                &cmd("SCAN")
                    .arg(17)
                    .arg("MATCH")
                    .arg("ticket:*")
                    .arg("COUNT")
                    .arg(SCAN_SIZE / 2)
                    .get_packed_command()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn glob_and_contains_use_match_and_can_resume_an_empty_page() -> Result<()> {
        for (filter, pattern) in [
            ("name", "*name*"),
            ("name:*", "name:*"),
            ("a?b", "a?b"),
            ("[ab]", "[ab]"),
        ] {
            let mut trace = ScanTrace::default();
            trace.replies.push_back((7, Vec::new()));
            let page = catalog(&mut trace, filter, 0, false, None).await?;
            assert_eq!(page.next, Some(7));
            assert_eq!(
                trace.commands,
                vec![
                    cmd("SCAN")
                        .arg(0)
                        .arg("MATCH")
                        .arg(pattern)
                        .arg("COUNT")
                        .arg(SCAN_SIZE)
                        .get_packed_command()
                ]
            );
        }
        let mut trace = ScanTrace::default();
        trace
            .replies
            .extend((1..=SEARCH_SCANS as u64).map(|next| (next, Vec::new())));
        trace.replies.push_back((0, vec![b"tail:match".to_vec()]));
        let empty = catalog(&mut trace, "match", 0, true, None).await?;
        assert!(empty.rows.is_empty() && !empty.truncated);
        assert_eq!(trace.commands.len(), SEARCH_SCANS);
        let cursor = empty.next.expect("continuation after empty batches");
        assert_eq!(cursor, SEARCH_SCANS as u64);
        let last = catalog(&mut trace, "match", cursor, true, None).await?;
        assert!(last.next.is_none());
        assert_eq!(last.rows.len(), 1);
        assert_eq!(
            trace.commands.get(SEARCH_SCANS),
            Some(
                &cmd("SCAN")
                    .arg(cursor)
                    .arg("MATCH")
                    .arg("*match*")
                    .arg("COUNT")
                    .arg(SCAN_SIZE)
                    .get_packed_command()
            )
        );
        Ok(())
    }

    #[test]
    fn permits_only_bounded_single_commands() -> Result<()> {
        for text in [
            "KEYS *",
            "MULTI",
            "SELECT 5",
            "GET x\nDEL x",
            "GET x;DEL",
            "DEL a b",
            "LRANGE items 0 -1",
            "XRANGE queue - +",
            "SCAN 0 COUNT 5000",
            "CONFIG GET dir",
            "HSCAN h 1 MATCH * COUNT 999",
            "RENAME k target",
            "EXPIRE a 0",
            "EVAL script 0",
        ] {
            assert!(
                arguments(text)
                    .and_then(|args| command_risk(&args))
                    .is_err()
            );
        }
        for text in [
            "sCaN 0 MATCH prefix:* COUNT 30",
            "XRANGE queue - + COUNT 4",
            "GET \"key with spaces\"",
            "zrange z 0 1 withscores",
        ] {
            assert_eq!(command_risk(&arguments(text)?)?, Risk::Read);
        }
        for text in [
            "SET name \"a b\" EX 30",
            "SADD team member",
            "XADD events * field value",
            "RENAMENX a b",
            "PERSIST k",
        ] {
            assert_eq!(command_risk(&arguments(text)?)?, Risk::Write);
        }
        Ok(())
    }

    #[test]
    fn distinguishes_binary_empty_and_missing_values() -> Result<()> {
        let page = tabulate(
            &["Value"],
            &[
                Value::Nil,
                Value::BulkString(Vec::new()),
                Value::BulkString(vec![255]),
            ],
        )?;
        assert_eq!(
            page.rows,
            vec![
                vec![None],
                vec![Some(String::new())],
                vec![Some("base64:/w==".into())]
            ]
        );
        Ok(())
    }

    pub(super) fn redis_source(port: u16) -> Source {
        Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            engine: crate::Engine::Redis,
            host: "127.0.0.1".into(),
            port,
            user: String::new(),
            database: "0".into(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        }
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_sparse_search_does_not_match_values() -> Result<()> {
        use std::{collections::BTreeSet, env};
        let mut source = redis_source(env::var("LUMA_DATABASE_TEST_REDIS_PORT")?.parse()?);
        source.database = "9".into();
        let password = zeroize::Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        let mut connection = connect(&source, &password).await?;
        let prefix = source.id.simple().to_string();
        let value_only = format!("value-only-{prefix}");
        for batch in 0..16 {
            let mut seed = redis::pipe();
            for index in 0..500 {
                seed.cmd("SET")
                    .arg(format!("{prefix}:filler:{batch}:{index}"))
                    .arg(&value_only)
                    .arg("EX")
                    .arg(300)
                    .ignore();
            }
            seed.query_async::<()>(&mut connection).await?;
        }
        for suffix in ["A1", "B2", "C3"] {
            cmd("SET")
                .arg(format!("{prefix}:ticket:{suffix}"))
                .arg(&value_only)
                .arg("EX")
                .arg(300)
                .query_async::<()>(&mut connection)
                .await?;
        }
        for (filter, regex, expected) in [
            (format!("{prefix}:ticket:"), false, vec!["A1", "B2", "C3"]),
            (format!("{prefix}:ticket:*"), false, vec!["A1", "B2", "C3"]),
            (format!("{prefix}:ticket:?2"), false, vec!["B2"]),
            (format!("{prefix}:ticket:[AB]*"), false, vec!["A1", "B2"]),
            (
                format!("^{prefix}:ticket:[AC][0-9]$"),
                true,
                vec!["A1", "C3"],
            ),
            (value_only.clone(), false, vec![]),
            (value_only.clone(), true, vec![]),
        ] {
            let mut found = BTreeSet::new();
            let mut visited = HashSet::new();
            let mut cursor = Some(0);
            while let Some(current) = cursor {
                ensure!(
                    visited.len() <= 256 && visited.insert(current),
                    "Invalid Redis cursor"
                );
                let operation = Operation::Search {
                    filter: filter.clone(),
                    cursor: current,
                    regex,
                };
                let page = execute(&source, &password, &operation, Risk::Read).await?;
                assert!(!page.truncated);
                for row in page.rows {
                    let [Some(name), Some(kind), Some(ttl)] = row.as_slice() else {
                        bail!("Incomplete Redis row");
                    };
                    assert_eq!(kind, "string");
                    assert!(ttl.parse::<u32>()? > 0);
                    found.insert(name.clone());
                }
                cursor = page.next;
            }
            assert!(visited.len() > 1);
            assert_eq!(
                found,
                expected
                    .into_iter()
                    .map(|suffix| format!("{prefix}:ticket:{suffix}"))
                    .collect()
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_types_and_ttl() -> Result<()> {
        use std::env;
        let source = redis_source(env::var("LUMA_DATABASE_TEST_REDIS_PORT")?.parse()?);
        let password = zeroize::Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        assert!(
            execute(&source, "invalid", &Operation::Test, Risk::Metadata)
                .await
                .is_err()
        );
        let prefix = source.id.to_string();
        for (kind, command, args) in [
            ("string", "SET", "marker"),
            ("hash", "HSET", "field marker"),
            ("set", "SADD", "marker"),
            ("list", "RPUSH", "marker"),
            ("zset", "ZADD", "1 marker"),
            ("stream", "XADD", "* field marker"),
        ] {
            let key = format!("{prefix}:{kind}");
            execute(
                &source,
                &password,
                &Operation::Query(format!("{command} {key} {args}")),
                Risk::Write,
            )
            .await?;
            let info = execute(
                &source,
                &password,
                &Operation::Describe(key.clone()),
                Risk::Read,
            )
            .await?;
            assert_eq!(
                info.rows
                    .first()
                    .and_then(|row| row.get(1))
                    .and_then(Option::as_deref),
                Some(kind)
            );
            let data = execute(
                &source,
                &password,
                &Operation::Browse {
                    object: key,
                    offset: 0,
                },
                Risk::Read,
            )
            .await?;
            assert!(
                data.rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|value| value == "marker")
            );
        }
        let keys = execute(
            &source,
            &password,
            &Operation::Catalog {
                filter: format!("{prefix}:*"),
                cursor: 0,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(keys.rows.len(), 6);
        for command in [
            format!("EXPIRE {prefix}:string 60"),
            format!("PERSIST {prefix}:string"),
            format!("RENAMENX {prefix}:string {prefix}:new"),
            format!("DEL {prefix}:new"),
        ] {
            let result =
                execute(&source, &password, &Operation::Query(command), Risk::Write).await?;
            assert_eq!(result.rows, vec![vec![Some("1".to_owned())]]);
        }

        let key = format!("{prefix}:large");
        let mut connection = connect(&source, &password).await?;
        cmd("SET")
            .arg(&key)
            .arg("x".repeat(MAX_CELL + 1))
            .query_async::<()>(&mut connection)
            .await?;
        let page = execute(
            &source,
            &password,
            &Operation::Browse {
                object: key.clone(),
                offset: 0,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(page.next, Some(MAX_CELL as u64));
        let page = execute(
            &source,
            &password,
            &Operation::Browse {
                object: key,
                offset: MAX_CELL as u64,
            },
            Risk::Read,
        )
        .await?;
        assert_eq!(page.rows, vec![vec![Some("x".to_owned())]]);
        Ok(())
    }
}
