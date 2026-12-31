use super::{GitBinary, LogSource, Oid, TimelineCommit, TimelineSource};
use anyhow::{Context as _, Result, ensure};
use futures::{
    FutureExt as _, StreamExt as _, TryStreamExt as _,
    stream::{self, BoxStream},
};
use smol::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use util::command::Stdio;

async fn field(
    reader: &mut (impl AsyncBufRead + Unpin),
    bytes: &mut Vec<u8>,
    limit: u64,
) -> Result<bool> {
    bytes.clear();
    if reader.take(limit + 1).read_until(0, bytes).await? == 0 {
        return Ok(false);
    }
    ensure!(
        bytes.pop() == Some(0),
        "Invalid or oversized Git timeline field"
    );
    Ok(true)
}

async fn record(
    reader: &mut (impl AsyncBufRead + Unpin),
    bytes: &mut Vec<u8>,
) -> Result<Option<TimelineCommit>> {
    if !field(reader, bytes, 64).await? {
        return Ok(None);
    }
    ensure!(
        matches!(bytes.len(), 40 | 64),
        "Incomplete Git timeline object id"
    );
    let sha = std::str::from_utf8(bytes)?.parse()?;
    ensure!(field(reader, bytes, 24).await?, "Missing commit time");
    let timestamp = std::str::from_utf8(bytes)?.parse()?;
    ensure!(field(reader, bytes, 64 * 1024).await?, "Missing author");
    let author = String::from_utf8_lossy(bytes).into_owned().into();
    ensure!(field(reader, bytes, 1024 * 1024).await?, "Missing subject");
    let subject = String::from_utf8_lossy(bytes).into_owned().into();
    Ok(Some(TimelineCommit {
        sha,
        timestamp,
        author,
        subject,
    }))
}

impl GitBinary {
    pub(super) async fn timeline_references(self) -> Result<Option<Vec<Oid>>> {
        // rev-parse lists tips without walking their ancestors. Mark replacement
        // refs with ^ so that they can never be mistaken for another visible
        // tip. A shallow boundary can change while the branch tips stay put.
        let mut child = self
            .build_command(&[
                "rev-parse",
                "--revs-only",
                "--is-shallow-repository",
                "--branches",
                "--remotes",
                "--tags",
                "--not",
                "--glob=refs/replace",
                "--not",
                "HEAD",
            ])
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("Missing Git reference output")?;
        let mut bytes = Vec::new();
        const LIMIT: u64 = 4 * 1024 * 1024;
        if stdout.take(LIMIT + 1).read_to_end(&mut bytes).await? > LIMIT as usize {
            return Ok(None);
        }
        ensure!(
            child.status().await?.success(),
            "Cannot read history references"
        );
        let mut lines = std::str::from_utf8(&bytes)?.lines();
        if lines.next() != Some("false") {
            return Ok(None);
        }
        let mut objects = Vec::new();
        for line in lines {
            if line.starts_with('^') {
                return Ok(None);
            }
            ensure!(matches!(line.len(), 40 | 64), "Invalid history reference");
            objects.push(line.parse()?);
        }
        Ok(Some(objects))
    }

    pub(super) fn timeline_commits(
        self,
        source: TimelineSource,
    ) -> BoxStream<'static, Result<TimelineCommit>> {
        let (source, offset, limit) = match source {
            TimelineSource::History { offset, limit } => (LogSource::All, offset, limit),
            TimelineSource::Commit(oid) => (LogSource::Sha(oid), 0, Some(1)),
        };
        if limit == Some(0) {
            return stream::empty().boxed();
        }
        async move {
            let source = source.get_args();
            let offset = format!("--skip={offset}");
            let limit = limit.map(|count| format!("--max-count={count}"));
            let mut args = vec![
                "log",
                "--no-show-signature",
                "--no-notes",
                "--no-decorate",
                "--no-patch",
                "--encoding=UTF-8",
                "--format=%H%x00%ct%x00%an%x00%s",
                "-z",
                &offset,
            ];
            args.extend(limit.as_deref());
            args.extend(source.iter().map(|arg| arg.as_ref()));
            // Multiple histories can be scanned at once. Restrict pack mappings
            // for this subprocess without changing the repository configuration.
            let mut child = self
                .build_command_with_config(
                    &[
                        ("core.packedGitWindowSize", "2m"),
                        ("core.packedGitLimit", "16m"),
                    ],
                    &args,
                )
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let stdout = child.stdout.take().context("Missing Git timeline output")?;
            let stdout = BufReader::with_capacity(64 * 1024, stdout);
            // The stream owns the process. Replacing a query must stop Git even
            // when it has started traversing a very large repository.
            anyhow::Ok(stream::try_unfold(
                (child, stdout, Vec::new()),
                |(mut child, mut stdout, mut buffer)| async move {
                    if let Some(commit) = record(&mut stdout, &mut buffer).await? {
                        return Ok(Some((commit, (child, stdout, buffer))));
                    }
                    ensure!(
                        child.status().await?.success(),
                        "Cannot load repository timeline"
                    );
                    Ok(None)
                },
            ))
        }
        .into_stream()
        .try_flatten()
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smol::io::Cursor;

    #[test]
    fn timeline_record_requires_complete_bounded_fields_and_accepts_empty_subjects() -> Result<()> {
        smol::block_on(async {
            let sha = "a".repeat(40);
            let mut bytes = Vec::new();
            let data = format!("{sha}\x001\0Ada\0\0{sha}\x002\0Léo\0快照\0");
            let mut input = Cursor::new(data.as_bytes());
            let one = record(&mut input, &mut bytes).await?.context("First")?;
            let two = record(&mut input, &mut bytes).await?.context("Second")?;
            assert!(one.subject.is_empty() && one.timestamp == 1);
            assert!(two.author == "Léo" && two.subject == "快照" && two.timestamp == 2);
            assert!(record(&mut input, &mut bytes).await?.is_none());
            for bad in [
                format!("{sha}\0"),
                format!("{sha}\x001\0Ada\0unterminated"),
                "a".repeat(200),
            ] {
                assert!(
                    record(&mut Cursor::new(bad.as_bytes()), &mut bytes)
                        .await
                        .is_err()
                );
            }
            Ok(())
        })
    }
}
