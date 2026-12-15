use super::{classify, length_command, open_connection};
use crate::{
    Engine, MAX_CELL, Operation, Page, Risk, Session,
    sql::export::{BATCH_BYTES, BATCH_ROWS, MAX_ROW_BYTES, Rejected},
};
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, channel::mpsc};
use redis::{Value, aio::MultiplexedConnection, cmd};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
};

const INCOMPLETE: &str = "Redis key changed or could not be read completely";
const MAX_SCANNED: u64 = 262_144;
const READ_COUNT: u64 = 32;

fn text(value: &Value) -> Result<&str> {
    let Value::BulkString(bytes) = value else {
        bail!(Rejected(INCOMPLETE))
    };
    utf8(bytes)
}

fn utf8(bytes: &[u8]) -> Result<&str> {
    ensure!(
        bytes.len() <= MAX_ROW_BYTES,
        Rejected("Export row exceeds 8 MiB")
    );
    std::str::from_utf8(bytes).map_err(|_| Rejected("Binary previews cannot be exported").into())
}

struct Export<'a> {
    session: &'a Session,
    cancel: &'a AtomicBool,
    output: &'a mut mpsc::Sender<Page>,
    columns: &'a [String],
    kind: &'a str,
    key: &'a str,
    page: Page,
    bytes: usize,
    count: u64,
}

impl Export<'_> {
    fn check(&self) -> Result<()> {
        ensure!(self.session.active(), Rejected("Database session closed"));
        ensure!(
            !self.cancel.load(Ordering::Acquire),
            Rejected("Export cancelled")
        );
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        self.check()?;
        if !self.page.rows.is_empty() {
            let mut batch = std::mem::take(&mut self.page);
            batch.columns = self.columns.to_vec();
            batch.redis_type = Some(self.kind.to_owned());
            self.output
                .send(batch)
                .await
                .map_err(|_| Rejected("Export writer stopped"))?;
            self.bytes = 0;
        }
        Ok(())
    }

    async fn row(&mut self, values: &[&str]) -> Result<()> {
        self.check()?;
        ensure!(values.len() == self.columns.len(), Rejected(INCOMPLETE));
        let size = values
            .iter()
            .map(|value| value.len() + size_of::<Option<String>>())
            .sum::<usize>();
        ensure!(size <= MAX_ROW_BYTES, Rejected("Export row exceeds 8 MiB"));
        if self.bytes + size > BATCH_BYTES || self.page.rows.len() == BATCH_ROWS {
            self.flush().await?;
            self.check()?;
        }
        // Page::push is for display and would clip long cells.
        self.page.rows.push(
            values
                .iter()
                .map(|value| Some((*value).to_owned()))
                .collect(),
        );
        self.page.numeric_cells.push(vec![false; values.len()]);
        self.page.binary_cells.push(vec![false; values.len()]);
        self.bytes += size;
        self.count += 1;
        Ok(())
    }

    async fn length(&self, connection: &mut MultiplexedConnection) -> Result<u64> {
        self.check()?;
        let kind: String = cmd("TYPE").arg(self.key).query_async(connection).await?;
        ensure!(kind == self.kind, Rejected(INCOMPLETE));
        let size: u64 = cmd(length_command(&kind)?)
            .arg(self.key)
            .query_async(connection)
            .await?;
        Ok(size)
    }

    async fn string(&mut self, connection: &mut MultiplexedConnection, length: u64) -> Result<()> {
        ensure!(
            length <= (MAX_ROW_BYTES - size_of::<Option<String>>()) as u64,
            Rejected("Export row exceeds 8 MiB")
        );
        let mut bytes = Vec::with_capacity(length as usize);
        while (bytes.len() as u64) < length {
            self.check()?;
            let first = bytes.len();
            let end = (first + MAX_CELL).min(length as usize);
            let value: Value = cmd("GETRANGE")
                .arg(self.key)
                .arg(first)
                .arg(end - 1)
                .query_async(connection)
                .await?;
            let Value::BulkString(chunk) = value else {
                bail!(Rejected(INCOMPLETE))
            };
            ensure!(chunk.len() == end - first, Rejected(INCOMPLETE));
            bytes.extend_from_slice(&chunk);
        }
        // A character can cross GETRANGE boundaries.
        self.row(&[utf8(&bytes)?]).await
    }

    async fn range(&mut self, connection: &mut MultiplexedConnection, length: u64) -> Result<()> {
        let sorted = self.kind == "zset";
        while self.count < length {
            self.check()?;
            let end = (self.count + READ_COUNT).min(length);
            let mut query = cmd(if sorted { "ZRANGE" } else { "LRANGE" });
            query.arg(self.key).arg(self.count).arg(end - 1);
            if sorted {
                query.arg("WITHSCORES");
            }
            let values: Vec<Value> = query.query_async(connection).await?;
            ensure!(
                values.len() as u64 == (end - self.count) * self.columns.len() as u64,
                Rejected(INCOMPLETE)
            );
            self.entries(&values, None).await?;
        }
        Ok(())
    }

    async fn entries(
        &mut self,
        values: &[Value],
        mut seen: Option<&mut HashSet<[u8; 32]>>,
    ) -> Result<()> {
        for fields in values.chunks(self.columns.len()) {
            let first = text(fields.first().context(Rejected(INCOMPLETE))?)?;
            if let Some(seen) = &mut seen {
                ensure!(
                    seen.insert(Sha256::digest(first.as_bytes()).into()),
                    Rejected(INCOMPLETE)
                );
            }
            match fields {
                [_] => self.row(&[first]).await?,
                [_, second] => self.row(&[first, text(second)?]).await?,
                _ => bail!(Rejected(INCOMPLETE)),
            }
        }
        Ok(())
    }

    async fn scan(&mut self, connection: &mut MultiplexedConnection, length: u64) -> Result<()> {
        ensure!(
            length <= MAX_SCANNED,
            Rejected("Redis set and hash exports are limited to 262144 members")
        );
        let command = if self.kind == "hash" {
            "HSCAN"
        } else {
            "SSCAN"
        };
        let mut cursor = 0;
        // COUNT is a hint. Compact collections may arrive in a single reply.
        // Reject duplicates instead of reporting a complete export with missing fields.
        let mut seen = HashSet::with_capacity(length as usize);
        for _ in 0..length + 32 {
            self.check()?;
            let (next, values): (u64, Vec<Value>) = cmd(command)
                .arg(self.key)
                .arg(cursor)
                .arg("COUNT")
                .arg(READ_COUNT)
                .query_async(connection)
                .await?;
            ensure!(
                values.len() <= (length - self.count) as usize * self.columns.len(),
                Rejected(INCOMPLETE)
            );
            self.entries(&values, Some(&mut seen)).await?;
            if next == 0 {
                ensure!(self.count == length, Rejected(INCOMPLETE));
                return Ok(());
            }
            ensure!(cursor != next, Rejected(INCOMPLETE));
            cursor = next;
        }
        bail!(Rejected(INCOMPLETE))
    }

    async fn stream(&mut self, connection: &mut MultiplexedConnection, length: u64) -> Result<()> {
        let mut start = String::from("-");
        let mut remaining = length;
        let mut last = (0, 0);
        while remaining > 0 {
            self.check()?;
            let count = remaining.min(READ_COUNT);
            let entries: Vec<Value> = cmd("XRANGE")
                .arg(self.key)
                .arg(&start)
                .arg("+")
                .arg("COUNT")
                .arg(count)
                .query_async(connection)
                .await?;
            ensure!(entries.len() as u64 == count, Rejected(INCOMPLETE));
            for entry in entries {
                let Value::Array(parts) = entry else {
                    bail!(Rejected(INCOMPLETE))
                };
                let [id, Value::Array(fields)] = parts.as_slice() else {
                    bail!(Rejected(INCOMPLETE))
                };
                let id = text(id)?;
                let (time, sequence) = id.split_once('-').context(Rejected(INCOMPLETE))?;
                let current = (time.parse::<u64>()?, sequence.parse::<u64>()?);
                ensure!(current > last && !fields.is_empty(), Rejected(INCOMPLETE));
                last = current;
                for pair in fields.chunks(2) {
                    let [field, value] = pair else {
                        bail!(Rejected(INCOMPLETE))
                    };
                    self.row(&[id, text(field)?, text(value)?]).await?;
                }
            }
            remaining -= count;
            if remaining > 0 {
                // Inclusive ranges also work on Redis versions before 6.2.
                start = match last.1.checked_add(1) {
                    Some(sequence) => format!("{}-{sequence}", last.0),
                    None => format!("{}-0", last.0.checked_add(1).context(Rejected(INCOMPLETE))?),
                };
            }
        }
        Ok(())
    }
}

pub(crate) async fn stream_export(
    session: &Session,
    secret: &str,
    operation: &Operation,
    expected: &[String],
    original_type: &str,
    cancel: &AtomicBool,
    output: &mut mpsc::Sender<Page>,
) -> Result<u64> {
    let Operation::Browse { object: key, .. } = operation else {
        bail!(Rejected(INCOMPLETE))
    };
    let source = session.source();
    ensure!(
        source.engine == Engine::Redis && classify(source, operation)? == Risk::Read,
        Rejected(INCOMPLETE)
    );
    let columns: &[&str] = match original_type {
        "list" | "string" => &["Value"],
        "hash" => &["Field", "Value"],
        "set" => &["Member"],
        "zset" => &["Member", "Score"],
        "stream" => &["ID", "Field", "Value"],
        _ => bail!(Rejected(INCOMPLETE)),
    };
    ensure!(
        expected == columns,
        Rejected("Result columns changed. Run the query again.")
    );
    let mut export = Export {
        session,
        cancel,
        output,
        columns: expected,
        kind: original_type,
        key,
        page: Page::default(),
        bytes: 0,
        count: 0,
    };
    export.check()?;
    let (_route, mut connection) = open_connection(source, secret, operation).await?;
    let length = export.length(&mut connection).await?;
    match original_type {
        "string" => export.string(&mut connection, length).await?,
        "list" | "zset" => export.range(&mut connection, length).await?,
        "hash" | "set" => export.scan(&mut connection, length).await?,
        "stream" => export.stream(&mut connection, length).await?,
        _ => bail!(Rejected(INCOMPLETE)),
    }
    // Redis reads are not a snapshot. Equal-length replacements can go undetected.
    ensure!(
        export.length(&mut connection).await? == length,
        Rejected(INCOMPLETE)
    );
    export.flush().await?;
    export.check()?;
    Ok(export.count)
}

#[cfg(test)]
mod tests {
    use super::super::{connect, execute, tests::redis_source};
    use super::*;
    use crate::Grant;
    use futures::StreamExt;
    use std::env;
    use zeroize::Zeroizing;

    async fn read(
        session: &Session,
        secret: &str,
        operation: &Operation,
        columns: &[String],
        kind: &str,
    ) -> Result<Vec<Vec<Option<String>>>> {
        let (mut output, input) = mpsc::channel(1);
        let cancel = AtomicBool::new(false);
        let read = async move {
            stream_export(
                session,
                secret,
                operation,
                columns,
                kind,
                &cancel,
                &mut output,
            )
            .await
        };
        let (result, pages) = futures::join!(read, input.collect::<Vec<_>>());
        let count = result?;
        let mut rows = Vec::new();
        for page in pages {
            assert_eq!(page.columns, columns);
            assert_eq!(page.redis_type.as_deref(), Some(kind));
            assert!(page.rows.len() <= BATCH_ROWS && !page.truncated && page.next.is_none());
            rows.extend(page.rows);
        }
        assert_eq!(count, rows.len() as u64);
        Ok(rows)
    }

    #[tokio::test]
    async fn rejects_mismatched_columns_commands_binary_duplicates_and_incomplete_fields()
    -> Result<()> {
        let session = Session::new(redis_source(0), Grant::None);
        let columns = vec![String::from("Field"), String::from("Value")];
        let browse = Operation::Browse {
            object: "key".into(),
            offset: 0,
        };
        for (operation, kind, reason) in [
            (
                &browse,
                "list",
                "Result columns changed. Run the query again.",
            ),
            (&Operation::Query("GET key".into()), "hash", INCOMPLETE),
            (
                &Operation::Catalog {
                    filter: String::new(),
                    cursor: 0,
                },
                "hash",
                INCOMPLETE,
            ),
        ] {
            assert!(
                read(&session, "", operation, &columns, kind)
                    .await
                    .is_err_and(|error| error.to_string() == reason)
            );
        }
        let (mut output, _input) = mpsc::channel(1);
        let cancel = AtomicBool::new(false);
        let mut export = Export {
            session: &session,
            cancel: &cancel,
            output: &mut output,
            columns: &columns,
            kind: "hash",
            key: "key",
            page: Page::default(),
            bytes: 0,
            count: 0,
        };
        export.row(&["field", "BLOB (1 bytes) 0xff"]).await?;
        assert_eq!(export.page.binary_cells, vec![vec![false; 2]]);
        let field = Value::BulkString(b"field".to_vec());
        let mut seen = HashSet::new();
        for (fields, reason) in [
            (vec![field.clone()], INCOMPLETE),
            (
                vec![field.clone(), Value::BulkString(vec![255])],
                "Binary previews cannot be exported",
            ),
            (vec![field.clone(); 4], INCOMPLETE),
        ] {
            seen.clear();
            assert!(
                export
                    .entries(&fields, Some(&mut seen))
                    .await
                    .is_err_and(|error| error.to_string() == reason)
            );
        }
        cancel.store(true, Ordering::Release);
        assert!(
            export
                .flush()
                .await
                .is_err_and(|error| error.to_string() == "Export cancelled")
        );
        cancel.store(false, Ordering::Release);
        session.close();
        assert!(
            export
                .flush()
                .await
                .is_err_and(|error| error.to_string() == "Database session closed")
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Luma Redis fixture"]
    async fn live_redis_exports_only_one_complete_key_from_the_beginning() -> Result<()> {
        const COUNT: usize = 613;
        let mut source = redis_source(env::var("LUMA_DATABASE_TEST_REDIS_PORT")?.parse()?);
        source.database = "8".into();
        let secret = Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD")?);
        let mut connection = connect(&source, &secret).await?;
        let key = |kind: &str| format!("{}:{kind}", source.id.simple());
        let value = format!("{}界", "x".repeat(MAX_CELL - 1));
        let mut seed = redis::pipe();
        for index in 0..COUNT {
            let item = format!("item-{index:04}");
            seed.cmd("RPUSH")
                .arg(key("list"))
                .arg(&item)
                .ignore()
                .cmd("SADD")
                .arg(key("set"))
                .arg(&item)
                .ignore()
                .cmd("ZADD")
                .arg(key("zset"))
                .arg(index)
                .arg(&item)
                .ignore()
                .cmd("HSET")
                .arg(key("hash"))
                .arg(&item)
                .arg(index)
                .ignore()
                .cmd("XADD")
                .arg(key("stream"))
                .arg(format!("1-{index}"))
                .arg("first")
                .arg(&item)
                .arg("second")
                .arg(index)
                .ignore();
        }
        seed.cmd("SET")
            .arg(key("string"))
            .arg(&value)
            .ignore()
            .cmd("SET")
            .arg(key("binary"))
            .arg(&[255_u8][..])
            .ignore()
            .cmd("SET")
            .arg(key("empty"))
            .arg("")
            .ignore();
        seed.query_async::<()>(&mut connection).await?;
        source.read_only = true;
        let session = Session::new(source.clone(), Grant::None);
        for kind in ["list", "set", "zset", "hash", "stream", "string"] {
            let operation = Operation::Browse {
                object: key(kind),
                offset: match kind {
                    "string" => MAX_CELL as u64,
                    "list" | "zset" => 300,
                    _ => 0,
                },
            };
            let preview = execute(&source, &secret, &operation, Risk::Read).await?;
            assert_eq!(preview.redis_type.as_deref(), Some(kind));
            let mut rows = read(&session, &secret, &operation, &preview.columns, kind).await?;
            if kind == "string" {
                assert_eq!(rows, vec![vec![Some(value.clone())]]);
                assert!(
                    read(&session, &secret, &operation, &preview.columns, "list")
                        .await
                        .is_err_and(|error| error.to_string() == INCOMPLETE)
                );
                continue;
            }
            if matches!(kind, "set" | "hash") {
                rows.sort();
            }
            let mut expected = Vec::new();
            for index in 0..COUNT {
                let item = Some(format!("item-{index:04}"));
                let number = Some(index.to_string());
                match kind {
                    "list" | "set" => expected.push(vec![item]),
                    "hash" | "zset" => expected.push(vec![item, number]),
                    "stream" => {
                        let id = Some(format!("1-{index}"));
                        expected.push(vec![id.clone(), Some("first".into()), item]);
                        expected.push(vec![id, Some("second".into()), number]);
                    }
                    _ => bail!(INCOMPLETE),
                }
            }
            assert_eq!(rows, expected);
        }
        let browse = |kind| Operation::Browse {
            object: key(kind),
            offset: 0,
        };
        let columns = vec!["Value".into()];
        let empty = read(&session, &secret, &browse("empty"), &columns, "string").await?;
        assert_eq!(empty, vec![vec![Some(String::new())]]);
        assert!(
            read(&session, &secret, &browse("binary"), &columns, "string")
                .await
                .is_err_and(|error| error.to_string() == "Binary previews cannot be exported")
        );
        let (mut output, mut input) = mpsc::channel(0);
        let cancel = AtomicBool::new(false);
        let list = browse("list");
        let send = stream_export(
            &session,
            &secret,
            &list,
            &columns,
            "list",
            &cancel,
            &mut output,
        );
        let stop = async {
            assert!(input.next().await.is_some());
            cancel.store(true, Ordering::Release);
        };
        let (result, ()) = futures::join!(send, stop);
        assert!(result.is_err_and(|error| error.to_string() == "Export cancelled"));
        Ok(())
    }
}
