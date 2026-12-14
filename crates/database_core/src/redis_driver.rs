use crate::{MAX_CELL, MAX_ROWS, Operation, Page, Risk, Source};
use anyhow::{Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use redis::{
    AsyncConnectionConfig, ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo, Value,
    aio::MultiplexedConnection, cmd,
};
use std::time::Duration;

const SCAN_SIZE: usize = 100;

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
    ensure!(
        source.database.is_empty() || source.database.parse::<u32>().is_ok(),
        "Specify a Redis database number"
    );
    Ok(match op {
        Operation::Routines
        | Operation::Routine(_)
        | Operation::RoutineUses(_)
        | Operation::Edit { .. } => {
            bail!("Unsupported row edit")
        }
        Operation::Test => Risk::Metadata,
        Operation::Catalog { filter, .. } => {
            ensure!(filter.len() <= 256, "Redis pattern is too long");
            Risk::Read
        }
        Operation::Describe(name) | Operation::Browse { object: name, .. } => {
            ensure!(valid_key(name), "Unsupported Redis key");
            Risk::Read
        }
        Operation::Query(input) => command_risk(&arguments(input)?)?,
    })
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
    connection: &mut MultiplexedConnection,
    filter: &str,
    cursor: u64,
) -> Result<Page> {
    let mut query = cmd("SCAN");
    query.arg(cursor);
    if !filter.is_empty() {
        let pattern = if filter.contains(['*', '?', '[']) {
            filter.to_owned()
        } else {
            format!("*{filter}*")
        };
        query.arg("MATCH").arg(pattern);
    }
    let (next, keys): (u64, Vec<Vec<u8>>) = query
        .arg("COUNT")
        .arg(SCAN_SIZE)
        .query_async(connection)
        .await?;
    let mut page = Page::new(&["Key", "Type", "TTL (s)"]);
    page.next = (next != 0).then_some(next);
    // COUNT is a hint. A single SCAN reply can contain more than the requested count.
    let mut names = Vec::new();
    let mut metadata = redis::pipe();
    for key in keys {
        let Some(name) = String::from_utf8(key).ok().filter(|name| valid_key(name)) else {
            page.truncated = true;
            continue;
        };
        if names.len() >= MAX_ROWS {
            page.truncated = true;
            break;
        }
        metadata.cmd("TYPE").arg(&name).cmd("TTL").arg(&name);
        names.push(name);
    }
    if !names.is_empty() {
        let info: Vec<Value> = metadata.query_async(connection).await?;
        for (name, fields) in names.into_iter().zip(info.chunks_exact(2)) {
            if let [Value::SimpleString(kind), Value::Int(ttl)] = fields
                && *ttl != -2
                && !page.push(vec![Some(name), Some(kind.clone()), Some(ttl.to_string())])
            {
                break;
            }
        }
    }
    Ok(page)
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
    let length_command = match kind.as_str() {
        "hash" => "HLEN",
        "set" => "SCARD",
        "zset" => "ZCARD",
        "list" => "LLEN",
        "stream" => "XLEN",
        "string" => "STRLEN",
        "none" => bail!("Redis key no longer exists"),
        _ => bail!("Unsupported Redis type"),
    };
    let length: u64 = cmd(length_command).arg(key).query_async(connection).await?;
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
        Operation::Catalog { cursor, .. } => usize::try_from(cursor & 31)?,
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

pub(super) async fn execute(
    source: &Source,
    secret: &str,
    op: &Operation,
    risk: Risk,
) -> Result<Page> {
    ensure!(classify(source, op)? == risk, "Redis operation changed");
    let route = crate::transport::open(source).await?;
    let mut connection = if matches!(&source.route, crate::Route::Cluster { .. }) {
        let mut primary = cluster_connection(source, secret, op).await?;
        if let Operation::Catalog { filter, cursor } = op {
            let node = cursor & 31;
            let mut page = catalog(&mut primary, filter, cursor >> 5).await?;
            // Pack the primary index separately from the server cursor. Reject overflow instead of skipping keys.
            page.next = match page.next {
                Some(next) if next <= u64::MAX >> 5 => Some((next << 5) | node),
                Some(_) => bail!("Redis cursor is too large"),
                None if node + 1 < source.route.nodes(source)?.len() as u64 => Some(node + 1),
                None => None,
            };
            return Ok(page);
        }
        primary
    } else {
        connect_endpoint(&route.source, secret, route.socket()).await?
    };
    match op {
        Operation::Routines
        | Operation::Routine(_)
        | Operation::RoutineUses(_)
        | Operation::Edit { .. } => {
            bail!("Unsupported row edit")
        }
        Operation::Test => run_command(&mut connection, &["PING".into()]).await,
        Operation::Catalog { filter, cursor } => catalog(&mut connection, filter, *cursor).await,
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

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_types_and_ttl() -> Result<()> {
        use std::env;
        let source = Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            name: "test".into(),
            engine: crate::Engine::Redis,
            host: "127.0.0.1".into(),
            port: env::var("LUMA_DATABASE_TEST_REDIS_PORT")?.parse()?,
            user: String::new(),
            database: "0".into(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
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
