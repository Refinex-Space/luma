use super::*;

const MERGE_INPUT_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct MergeInputs {
    pub base: Option<Arc<str>>,
    pub ours: Arc<str>,
    pub theirs: Arc<str>,
    pub working: Arc<str>,
    pub stages: [Option<Oid>; 3],
    pub head: Oid,
}

impl std::fmt::Debug for MergeInputs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MergeInputs")
            .field("stages", &self.stages)
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

fn text(contents: Vec<u8>) -> Result<Arc<str>> {
    anyhow::ensure!(
        contents.len() <= MERGE_INPUT_LIMIT && !contents.contains(&0),
        "Unsupported merge input"
    );
    let source = String::from_utf8(contents).context("Non-UTF-8 merge input")?;
    let source = source.strip_prefix('\u{feff}').unwrap_or(&source);
    Ok(source.replace("\r\n", "\n").into())
}

fn index_stages(output: &[u8], path: &RepoPath) -> Result<[Option<Oid>; 3]> {
    let mut stages = [None; 3];
    for line in output
        .split(|byte| *byte == 0)
        .filter(|line| !line.is_empty())
    {
        let (header, name) = std::str::from_utf8(line)?
            .split_once('\t')
            .context("Invalid index entry")?;
        anyhow::ensure!(path.as_unix_str() == name, "Unexpected conflict path");
        let mut fields = header.split(' ');
        anyhow::ensure!(
            matches!(fields.next(), Some("100644" | "100755")),
            "Not a regular file"
        );
        let oid = fields
            .next()
            .context("Missing conflict object")?
            .parse::<Oid>()?;
        let stage = match fields.next() {
            Some("1") => 0,
            Some("2") => 1,
            Some("3") => 2,
            _ => bail!("Unexpected index stage"),
        };
        anyhow::ensure!(
            fields.next().is_none() && stages[stage].replace(oid).is_none(),
            "Duplicate index stage"
        );
    }
    anyhow::ensure!(
        stages[1].is_some() && stages[2].is_some(),
        "Both versions must exist"
    );
    Ok(stages)
}

pub(super) async fn read_blob(git: &GitBinary, oid: Oid) -> Result<Arc<str>> {
    let id = oid.to_string();
    let size = git.run(&["cat-file", "-s", &id]).await?;
    anyhow::ensure!(
        size.trim().parse::<usize>()? <= MERGE_INPUT_LIMIT,
        "Merge input too large"
    );
    let result = git
        .build_command(&["cat-file", "blob", &id])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await?;
    anyhow::ensure!(result.status.success(), "Cannot read conflict version");
    text(result.stdout)
}

pub(super) fn read(
    repository: &RealGitRepository,
    path: RepoPath,
) -> BoxFuture<'_, Result<MergeInputs>> {
    let git = repository.git_binary_in_worktree();
    let trust = repository.is_trusted.clone();
    repository
        .executor
        .spawn(async move {
            let git = git?;
            anyhow::ensure!(
                git.is_trusted && trust.load(std::sync::atomic::Ordering::Acquire),
                "Untrusted repository"
            );
            let relative = path.as_unix_str();
            anyhow::ensure!(!relative.is_empty(), "Missing conflict path");
            let root = smol::fs::canonicalize(&git.working_directory).await?;
            let file = root.join(path.as_std_path());
            // A literal index path can still traverse a symlink substituted on disk.
            anyhow::ensure!(
                smol::fs::canonicalize(&file).await? == file,
                "Conflict path changed"
            );
            let meta = smol::fs::symlink_metadata(&file).await?;
            anyhow::ensure!(
                meta.is_file() && meta.len() <= MERGE_INPUT_LIMIT as u64,
                "Unsupported working file"
            );
            let output = git
                .build_command(&[
                    "--literal-pathspecs",
                    "ls-files",
                    "-u",
                    "-z",
                    "--",
                    relative,
                ])
                .output()
                .await?;
            anyhow::ensure!(output.status.success(), "Cannot read conflict stages");
            let stages = index_stages(&output.stdout, &path)?;
            let [base, Some(ours), Some(theirs)] = stages else {
                bail!("Incomplete conflict")
            };
            let head = git
                .run(&["rev-parse", "--verify", "HEAD"])
                .await?
                .trim()
                .parse()?;
            let working = text(smol::fs::read(file).await?)?;
            let ours = read_blob(&git, ours).await?;
            let theirs = read_blob(&git, theirs).await?;
            let base = match base {
                Some(oid) => Some(read_blob(&git, oid).await?),
                None => None,
            };
            Ok(MergeInputs {
                base,
                ours,
                theirs,
                working,
                stages,
                head,
            })
        })
        .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_stage_parser_rejects_links_duplicates_missing_sides_and_extra_matches() {
        let file = RepoPath::new("name [a]").expect("literal path");
        let id = "a".repeat(40);
        let pair = format!("100644 {id} 2\tname [a]\0");
        let pair = format!("{pair}100755 {id} 3\tname [a]\0");
        assert!(index_stages(pair.as_bytes(), &file).expect("add/add")[0].is_none());
        for bad in [
            pair.replace("100755", "120000"),
            pair.replace("name [a]", "name a"),
            pair.replace(" 3\t", " 2\t"),
            String::new(),
        ] {
            assert!(index_stages(bad.as_bytes(), &file).is_err());
        }
        assert!(text(vec![1, 0, 2]).is_err());
        assert!(text(vec![0xff]).is_err());
        assert_eq!(&*text(b"a\r\nb\r\n".to_vec()).expect("text"), "a\nb\n");
    }
}
