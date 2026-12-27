use super::{GitBinary, RealGitRepository};
use crate::Oid;
use anyhow::{Context as _, Result, bail, ensure};
use futures::{FutureExt as _, channel::oneshot, future::BoxFuture};
use std::{
    collections::HashSet,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use util::{command::Stdio, rel_path::RelPath};
use uuid::Uuid;

const MAX_COMMITS: usize = 32;

// Git appends the todo path as one quoted argument. No labels, subjects or
// paths from the repository are interpolated into the shell program.
const SEQUENCE_EDITOR: &str = r#"edit() {
    dir=${1%/*}
    IFS= read -r original < "$dir/orig-head" &&
    IFS= read -r base < "$dir/onto" &&
    test "$original" = "$LUMA_REBASE_HEAD" &&
    test "$base" = "$LUMA_REBASE_BASE" &&
    test "$(git hash-object --no-filters -- "$dir/head-name")" = "$LUMA_REBASE_BRANCH_OID" &&
    (set -C; printf '%s' "$LUMA_REBASE_PLAN" > "$dir/luma-plan") &&
    printf '%s' "$LUMA_REBASE_PLAN" > "$1"
}; edit"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Pick,
    Fixup,
    Drop,
}

impl Action {
    fn command(self) -> &'static str {
        match self {
            Self::Pick => "pick",
            Self::Fixup => "fixup",
            Self::Drop => "drop",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Step {
    pub oid: Oid,
    pub subject: String,
    pub action: Action,
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    branch: String,
    head: Oid,
    base: Oid,
    oldest: Oid,
    upstream: Option<(String, Oid)>,
    worktree: PathBuf,
    git_dir: PathBuf,
}

#[derive(Clone)]
pub struct Plan {
    target: Target,
    id: Uuid,
    pub steps: Vec<Step>,
}

impl Plan {
    #[cfg(feature = "test-support")]
    pub fn for_test(base: Oid, oldest: Oid, head: Oid) -> Self {
        Self {
            target: Target {
                branch: "refs/heads/topic".into(),
                base,
                head,
                oldest,
                upstream: None,
                worktree: PathBuf::new(),
                git_dir: PathBuf::new(),
            },
            id: Uuid::new_v4(),
            steps: [oldest, head]
                .into_iter()
                .map(|oid| Step {
                    oid,
                    subject: oid.display_short(),
                    action: Action::Pick,
                })
                .collect(),
        }
    }

    pub fn branch(&self) -> &str {
        &self.target.branch
    }

    pub fn base(&self) -> Oid {
        self.target.base
    }

    pub fn backup(&self) -> String {
        backup_ref(self.id)
    }

    fn sequence(&self, current: &Self) -> Result<String> {
        ensure!(self.target == current.target, Failure::Changed);
        ensure!(self.steps != current.steps, Failure::InvalidPlan);
        let mut expected = current
            .steps
            .iter()
            .map(|step| step.oid)
            .collect::<HashSet<_>>();
        let mut picked = false;
        let mut sequence = String::new();
        for step in &self.steps {
            ensure!(expected.remove(&step.oid), Failure::InvalidPlan);
            ensure!(step.action != Action::Fixup || picked, Failure::InvalidPlan);
            picked |= step.action == Action::Pick;
            sequence.push_str(&format!("{} {}\n", step.action.command(), step.oid));
        }
        ensure!(expected.is_empty(), Failure::InvalidPlan);
        Ok(sequence)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum WorktreeContent {
    Missing,
    File(Oid, fs::Permissions),
    Symlink(PathBuf),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    id: Uuid,
    branch: String,
    original: Oid,
    detached: Oid,
    stopped: Oid,
    state: Vec<u8>,
    status: String,
    index: String,
    unmerged: String,
    worktree: Vec<WorktreeContent>,
}

impl Session {
    pub fn backup(&self) -> String {
        backup_ref(self.id)
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn original(&self) -> Oid {
        self.original
    }
}

// A job may wait in the queue or spend time checking a long history. Ask
// the foreground owner once more just before the first write.
pub type Authorization = oneshot::Sender<oneshot::Sender<()>>;

pub enum Request {
    Preview {
        branch: String,
        head: Oid,
        oldest: Oid,
    },
    Start {
        plan: Plan,
        authorize: Authorization,
    },
    Inspect {
        head: Oid,
    },
    Resume {
        session: Session,
        abort: bool,
        authorize: Authorization,
    },
}

pub enum Outcome {
    Preview(Plan),
    Paused(Session),
    Completed { backup: String, aborted: bool },
}

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("Cannot verify local Git history")]
    InvalidRepository,
    #[error("The repository or branch changed")]
    Changed,
    #[error("This branch is protected")]
    Protected,
    #[error("The range is not a local linear history")]
    InvalidRange,
    #[error("A remote-tracking branch contains the selected commits")]
    Published,
    #[error("The upstream is missing or has diverged")]
    Upstream,
    #[error("There are uncommitted changes")]
    Dirty,
    #[error("Another Git operation is in progress")]
    Busy,
    #[error("Invalid rebase plan")]
    InvalidPlan,
    #[error("Could not create a unique backup ref")]
    Backup,
    #[error("Cannot verify ownership of this rebase")]
    Foreign,
    #[error("Unresolved or unrelated changes in this rebase")]
    Unresolved,
    #[error("Git could not complete the rebase")]
    Execution,
}

pub(super) fn run(
    repository: &RealGitRepository,
    request: Request,
) -> BoxFuture<'static, Result<Outcome>> {
    let git = repository.git_binary_in_worktree();
    let trusted = repository.is_trusted.clone();
    let common_dir = repository.common_dir.clone();
    repository
        .executor
        .spawn(async move {
            let git =
                git.map_err(|_| Failure::InvalidRepository)?
                    .envs(collections::HashMap::from_iter([
                        ("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned()),
                        ("GIT_ALLOW_PROTOCOL".to_owned(), String::new()),
                        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
                        ("GIT_NO_REPLACE_OBJECTS".to_owned(), "1".to_owned()),
                    ]));
            let local = Local {
                git,
                trusted,
                common_dir,
            };
            local.execute(request).await.map_err(|error| {
                // Never send raw Git output, file contents or environment to UI/logs.
                error
                    .downcast::<Failure>()
                    .unwrap_or(Failure::InvalidRepository)
                    .into()
            })
        })
        .boxed()
}

fn backup_ref(id: Uuid) -> String {
    format!("refs/luma/rebase/{}", id.simple())
}

fn oid(text: &str) -> Result<Oid> {
    // Oid::from_str also accepts abbreviated SHA-1s.
    let value = text.parse::<Oid>()?;
    ensure!(
        value.to_string() == text && !value.is_zero(),
        Failure::Changed
    );
    Ok(value)
}

struct Local {
    git: GitBinary,
    trusted: Arc<AtomicBool>,
    common_dir: PathBuf,
}

impl Local {
    fn trusted(&self) -> Result<()> {
        ensure!(
            self.git.is_trusted && self.trusted.load(Ordering::Acquire),
            Failure::Changed
        );
        Ok(())
    }

    async fn authorize(&self, permission: Authorization) -> Result<()> {
        let (allow, allowed) = oneshot::channel();
        permission.send(allow).map_err(|_| Failure::Changed)?;
        allowed.await.map_err(|_| Failure::Changed)?;
        self.trusted()
    }

    async fn execute(&self, request: Request) -> Result<Outcome> {
        self.trusted()?;
        self.verify_worktree().await?;
        match request {
            Request::Preview {
                branch,
                head,
                oldest,
            } => {
                let plan = self.preview(branch, head, oldest).await?;
                Ok(Outcome::Preview(plan))
            }
            Request::Start { plan, authorize } => self.start(plan, authorize).await,
            Request::Inspect { head } => Ok(Outcome::Paused(self.inspect(head, false).await?)),
            Request::Resume {
                session,
                abort,
                authorize,
            } => self.resume(session, abort, authorize).await,
        }
    }

    async fn checked(&self, args: &[&str]) -> Result<String> {
        self.trusted()?;
        let output = self.git.build_command(args).output().await?;
        // for-each-ref can otherwise skip broken refs with only a warning.
        ensure!(
            output.status.success() && output.stderr.is_empty(),
            Failure::InvalidRepository
        );
        let mut text = String::from_utf8(output.stdout)?;
        if text.ends_with('\n') {
            text.pop();
        }
        Ok(text)
    }

    async fn verify_worktree(&self) -> Result<()> {
        let git_dir = self.checked(&["rev-parse", "--absolute-git-dir"]).await?;
        let worktree = self.checked(&["rev-parse", "--show-toplevel"]).await?;
        ensure!(
            fs::canonicalize(git_dir)? == fs::canonicalize(&self.git.git_directory)?
                && fs::canonicalize(worktree)? == fs::canonicalize(&self.git.working_directory)?
                && self
                    .checked(&["rev-parse", "--is-shallow-repository"])
                    .await?
                    == "false"
                && !self.common_dir.join("info/grafts").try_exists()?,
            Failure::InvalidRepository
        );
        Ok(())
    }

    fn verify_idle(&self, resuming: bool) -> Result<()> {
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "APPLY_HEAD",
            "BISECT_START",
            crate::REBASE_APPLY_DIR,
            crate::SEQUENCER_DIR,
            crate::BISECT_LOG,
            "index.lock",
            "HEAD.lock",
            "MERGE_AUTOSTASH",
        ] {
            ensure!(
                !self.git.git_directory.join(marker).try_exists()?,
                Failure::Busy
            );
        }
        if !resuming {
            for marker in ["REBASE_HEAD", crate::REBASE_MERGE_DIR] {
                ensure!(
                    !self.git.git_directory.join(marker).try_exists()?,
                    Failure::Busy
                );
            }
        }
        Ok(())
    }

    async fn config(&self, key: &str) -> Result<Option<String>> {
        let output = self
            .git
            .build_command(&["config", "--get-all", key])
            .output()
            .await?;
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok(None);
        }
        let text = String::from_utf8(output.stdout)?;
        let value = text.strip_suffix('\n').context(Failure::Upstream)?;
        ensure!(
            output.status.success() && !value.is_empty() && !value.contains('\n'),
            Failure::Upstream
        );
        Ok(Some(value.to_owned()))
    }

    async fn publication(
        &self,
        branch: &str,
        oldest: Oid,
        base: Oid,
    ) -> Result<Option<(String, Oid)>> {
        let name = branch
            .strip_prefix("refs/heads/")
            .context(Failure::Changed)?;
        self.git.validate_branch_name(name).await?;
        ensure!(
            !matches!(
                name.to_ascii_lowercase().as_str(),
                "main" | "master" | "trunk" | "develop"
            ) && self
                .config(&format!("branch.{name}.protected"))
                .await?
                .is_none_or(|v| v == "false"),
            Failure::Protected
        );
        let remote_heads = self
            .checked(&[
                "for-each-ref",
                "--format=%(refname)%00%(symref)",
                "refs/remotes/",
            ])
            .await?;
        for entry in remote_heads.lines() {
            let (remote, target) = entry.split_once('\0').context(Failure::InvalidRepository)?;
            if let Some(prefix) = remote.strip_suffix("/HEAD") {
                ensure!(target != format!("{prefix}/{name}"), Failure::Protected);
            }
        }
        // Every newer commit is a descendant of the oldest one. A single
        // containment walk therefore covers the entire checked linear range.
        ensure!(
            self.checked(&[
                "for-each-ref",
                "--format=%(refname)",
                &format!("--contains={oldest}"),
                "refs/remotes/",
            ])
            .await?
            .is_empty(),
            Failure::Published
        );
        let remote = self.config(&format!("branch.{name}.remote")).await?;
        let merge = self.config(&format!("branch.{name}.merge")).await?;
        match (remote, merge) {
            (None, None) => Ok(None),
            (Some(remote), Some(merge)) => {
                let source = merge
                    .strip_prefix("refs/heads/")
                    .context(Failure::Upstream)?;
                let tracking = format!("refs/remotes/{remote}/{source}");
                let details = self
                    .checked(&["for-each-ref", "--format=%(refname)%00%(upstream)", branch])
                    .await?;
                ensure!(
                    details == format!("{branch}\0{tracking}"),
                    Failure::Upstream
                );
                let tip = self
                    .checked(&["show-ref", "--verify", "--hash", &tracking])
                    .await
                    .map_err(|_| Failure::Upstream)?;
                self.checked(&["merge-base", "--is-ancestor", &tip, &base.to_string()])
                    .await
                    .map_err(|_| Failure::Upstream)?;
                Ok(Some((tracking, oid(&tip)?)))
            }
            _ => bail!(Failure::Upstream),
        }
    }

    async fn status(&self) -> Result<String> {
        self.checked(&[
            "status",
            "--porcelain=v1",
            "--no-renames",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .await
    }

    // A file or symlink at an ancestor also collides with a checkout of a
    // nested file. Never follow such an ancestor when examining local data.
    fn worktree_entry<'a>(&self, path: &'a str) -> Result<Option<(&'a str, fs::Metadata)>> {
        let relative = RelPath::from_unix_str(path)?;
        ensure!(
            !relative.is_empty() && !(cfg!(windows) && path.contains(['\\', ':'])),
            Failure::Unresolved
        );
        for component in relative.ancestors().rev().skip(1) {
            let entry = self.git.working_directory.join(component.as_std_path());
            let metadata = match fs::symlink_metadata(entry) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_dir() || component == relative {
                return Ok(Some((component.as_unix_str(), metadata)));
            }
        }
        Ok(None)
    }

    async fn verify_replay_paths(&self, base: Oid, head: Oid) -> Result<()> {
        // An ignored file can be overwritten while Git checks out the base
        // or any intermediate commit, even if it is absent from both tips.
        let paths = self
            .checked(&[
                "log",
                "--format=",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-notes",
                "-z",
                &format!("{base}..{head}"),
                "--",
            ])
            .await?;
        let mut candidates = HashSet::new();
        for path in paths.split('\0').filter(|path| !path.is_empty()) {
            if let Some((entry, _)) = self.worktree_entry(path)? {
                candidates.insert(entry);
            }
        }
        let candidates = candidates.into_iter().collect::<Vec<_>>();
        // ls-files --others deliberately includes ignored files unless
        // --exclude-standard is passed. Scope the search to literal paths.
        for paths in candidates.chunks(64) {
            let mut args = vec!["--literal-pathspecs", "ls-files", "--others", "-z", "--"];
            args.extend_from_slice(paths);
            ensure!(self.checked(&args).await?.is_empty(), Failure::Dirty);
        }
        Ok(())
    }

    async fn worktree_content(&self, path: &str) -> Result<WorktreeContent> {
        let Some((entry, metadata)) = self.worktree_entry(path)? else {
            return Ok(WorktreeContent::Missing);
        };
        ensure!(entry == path, Failure::Unresolved);
        if metadata.is_symlink() {
            return Ok(WorktreeContent::Symlink(fs::read_link(
                self.git.working_directory.join(path),
            )?));
        }
        ensure!(metadata.is_file(), Failure::Unresolved);
        // Compare actual bytes without running clean filters or writing a blob.
        let hash = self
            .checked(&["hash-object", "--no-filters", "--", path])
            .await?;
        Ok(WorktreeContent::File(oid(&hash)?, metadata.permissions()))
    }

    async fn verify_head(&self, branch: &str, head: Oid) -> Result<()> {
        ensure!(
            self.checked(&["symbolic-ref", "--no-recurse", "HEAD"])
                .await
                .as_deref()
                .ok()
                == Some(branch)
                && self.checked(&["rev-parse", "--verify", "HEAD"]).await? == head.to_string(),
            Failure::Changed
        );
        Ok(())
    }

    async fn preview(&self, branch: String, head: Oid, oldest: Oid) -> Result<Plan> {
        self.verify_idle(false)?;
        self.verify_head(&branch, head).await?;
        let log = self
            .checked(&[
                "log",
                "--no-notes",
                "--no-patch",
                "--first-parent",
                "--format=%H%x00%P%x00%s",
                "-z",
                &format!("--max-count={MAX_COMMITS}"),
                &head.to_string(),
                "--",
            ])
            .await?;
        let mut fields = log.split_terminator('\0');
        let mut steps = Vec::new();
        let mut expected = head;
        let base = loop {
            let commit = fields.next().context(Failure::InvalidRange)?;
            let parents = fields.next().context(Failure::InvalidRange)?;
            let subject = fields.next().context(Failure::InvalidRange)?;
            ensure!(
                commit == expected.to_string() && !parents.contains(' '),
                Failure::InvalidRange
            );
            let parent = oid(parents).map_err(|_| Failure::InvalidRange)?;
            steps.push(Step {
                oid: expected,
                subject: subject.chars().take(240).collect(),
                action: Action::Pick,
            });
            if expected == oldest {
                break parent;
            }
            expected = parent;
        };
        steps.reverse();
        let upstream = self.publication(&branch, oldest, base).await?;
        ensure!(self.status().await?.is_empty(), Failure::Dirty);
        self.verify_replay_paths(base, head).await?;
        self.verify_head(&branch, head).await?;
        self.verify_idle(false)?;
        self.trusted()?;
        Ok(Plan {
            target: Target {
                branch,
                head,
                base,
                oldest,
                upstream,
                worktree: self.git.working_directory.clone(),
                git_dir: self.git.git_directory.clone(),
            },
            id: Uuid::new_v4(),
            steps,
        })
    }

    async fn input(&self, args: &[&str], value: &str) -> Result<String> {
        use futures::AsyncWriteExt as _;
        let mut child = self
            .git
            .build_command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().context(Failure::InvalidRepository)?;
        stdin.write_all(value.as_bytes()).await?;
        drop(stdin);
        let output = child.output().await?;
        ensure!(output.status.success(), Failure::InvalidRepository);
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn command(&self, args: &[&str]) -> util::command::Command {
        let mut command = self.git.build_command_with_config(
            &[
                ("core.commentChar", "#"),
                ("rebase.updateRefs", "false"),
                ("rebase.autoStash", "false"),
                ("rebase.abbreviateCommands", "false"),
                ("rebase.instructionFormat", "%H"),
                ("rerere.enabled", "false"),
            ],
            args,
        );
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("GIT_EDITOR", ":");
        command
    }

    async fn start(&self, plan: Plan, authorize: Authorization) -> Result<Outcome> {
        let target = &plan.target;
        let current = self
            .preview(target.branch.clone(), target.head, target.oldest)
            .await?;
        let sequence = plan.sequence(&current)?;
        let backup = plan.backup();
        let branch_oid = self
            .input(&["hash-object", "--stdin"], &format!("{}\n", target.branch))
            .await?;
        let branch_oid = oid(&branch_oid)?;
        let mut transaction = format!(
            "verify {} {}\ncreate {backup} {}\n",
            target.branch, target.head, target.head,
        );
        if let Some((upstream, tip)) = &target.upstream {
            transaction.push_str(&format!("verify {upstream} {tip}\n"));
        }
        self.authorize(authorize).await?;
        self.verify_worktree().await?;
        // A fetch during authorization can publish the range through a new
        // tracking ref, which is not covered by the upstream ref transaction.
        let confirmed = self
            .preview(target.branch.clone(), target.head, target.oldest)
            .await?;
        ensure!(confirmed.target == current.target, Failure::Changed);
        self.input(
            &[
                "update-ref",
                "--no-deref",
                "-m",
                "Luma: interactive rebase backup",
                "--stdin",
            ],
            &transaction,
        )
        .await
        .map_err(|_| Failure::Backup)?;
        self.verify_head(&target.branch, target.head).await?;
        self.verify_idle(false)?;
        self.trusted()?;
        let base = target.base.to_string();
        let completed = self
            .command(&[
                "rebase",
                "--interactive",
                "--no-autostash",
                "--no-update-refs",
                "--no-autosquash",
                "--no-rebase-merges",
                "--reapply-cherry-picks",
                "--no-fork-point",
                "--onto",
                &base,
                &base,
            ])
            .env("GIT_SEQUENCE_EDITOR", SEQUENCE_EDITOR)
            .env("LUMA_REBASE_PLAN", &sequence)
            .env("LUMA_REBASE_HEAD", target.head.to_string())
            .env("LUMA_REBASE_BASE", base)
            .env("LUMA_REBASE_BRANCH_OID", branch_oid.to_string())
            .status()
            .await
            .map_err(|_| Failure::Execution)?
            .success();
        if completed {
            return Ok(Outcome::Completed {
                backup,
                aborted: false,
            });
        }
        let session = self
            .record_pause(plan.id, target, &sequence)
            .await
            .map_err(|_| Failure::Execution)?;
        Ok(Outcome::Paused(session))
    }

    fn rebase_dir(&self) -> Result<PathBuf> {
        self.verify_idle(true)?;
        let dir = self.git.git_directory.join(crate::REBASE_MERGE_DIR);
        ensure!(
            fs::symlink_metadata(&dir).is_ok_and(|info| info.is_dir()),
            Failure::Foreign
        );
        for name in ["autostash", "update-refs", "strategy", "strategy_opts"] {
            ensure!(!dir.join(name).try_exists()?, Failure::Foreign);
        }
        Ok(dir)
    }

    fn plan_files(&self, dir: &Path) -> Result<(String, Oid)> {
        let sequence = read_file(dir, "luma-plan")?;
        let done = read_file(dir, "done")?;
        let todo = read_file(dir, "git-rebase-todo")?;
        ensure!(
            sequence == format!("{done}{todo}") && sequence.lines().count() <= MAX_COMMITS,
            Failure::Foreign
        );
        // External edits must never introduce exec, update-ref or any
        // other instruction into a continuation.
        for line in sequence.lines() {
            let (action, commit) = line.split_once(' ').context(Failure::Foreign)?;
            ensure!(
                matches!(action, "pick" | "drop" | "fixup"),
                Failure::Foreign
            );
            oid(commit)?;
        }
        let stopped = oid(read_file(dir, "stopped-sha")?.trim_end())?;
        ensure!(
            done.lines()
                .last()
                .is_some_and(|line| line.ends_with(&stopped.to_string())),
            Failure::Foreign
        );
        Ok((sequence, stopped))
    }

    async fn record_pause(&self, id: Uuid, target: &Target, sequence: &str) -> Result<Session> {
        let dir = self.rebase_dir()?;
        let (recorded, stopped) = self.plan_files(&dir)?;
        ensure!(
            recorded == sequence
                && read_file(&dir, "head-name")?.trim_end() == target.branch
                && read_file(&dir, "orig-head")?.trim_end() == target.head.to_string()
                && read_file(&dir, "onto")?.trim_end() == target.base.to_string(),
            Failure::Foreign
        );
        let detached = oid(&self.checked(&["rev-parse", "--verify", "HEAD"]).await?)?;
        let status = self.status().await?;
        let state = self.state(target, id, detached, stopped, sequence, &status)?;
        self.trusted()?;
        // Keep ownership in Git's per-worktree operation directory. Native
        // completion/abort removes it; a later external rebase has no marker.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(format!("luma-{stopped}")))?;
        file.write_all(state.as_bytes())?;
        self.inspect(detached, false).await
    }

    fn state(
        &self,
        target: &Target,
        id: Uuid,
        detached: Oid,
        stopped: Oid,
        sequence: &str,
        status: &str,
    ) -> Result<String> {
        let upstream = target
            .upstream
            .as_ref()
            .map(|(name, tip)| format!("{name} {tip}"))
            .unwrap_or_default();
        let git_dir = self.git.git_directory.to_str().context(Failure::Foreign)?;
        let worktree = self
            .git
            .working_directory
            .to_str()
            .context(Failure::Foreign)?;
        Ok(format!(
            "{id}\0{}\0{upstream}\0{git_dir}\0{worktree}\0{}\0{}\0{}\0{detached}\0{stopped}\0{sequence}\0{status}",
            target.oldest, target.branch, target.head, target.base,
        ))
    }

    async fn inspect(&self, detached: Oid, continuing: bool) -> Result<Session> {
        let dir = self.rebase_dir()?;
        let (sequence, stopped) = self.plan_files(&dir)?;
        let state = read_file(&dir, &format!("luma-{stopped}"))?;
        let (target, id, allowed) = self.parse_state(&dir, &state)?;
        ensure!(
            self.state(&target, id, detached, stopped, &sequence, allowed)? == state
                && self
                    .checked(&["branch", "--show-current"])
                    .await?
                    .is_empty()
                && self.checked(&["rev-parse", "--verify", "HEAD"]).await? == detached.to_string()
                && self
                    .checked(&["rev-parse", "--verify", "REBASE_HEAD"])
                    .await?
                    == stopped.to_string(),
            Failure::Foreign
        );
        for reference in [&target.branch, &backup_ref(id)] {
            let details = self
                .checked(&[
                    "for-each-ref",
                    "--format=%(refname)%00%(objectname)%00%(symref)",
                    reference,
                ])
                .await?;
            ensure!(
                details == format!("{reference}\0{}\0", target.head),
                Failure::Foreign
            );
        }
        if continuing {
            let upstream = self
                .publication(&target.branch, target.oldest, target.base)
                .await?;
            ensure!(upstream == target.upstream, Failure::Upstream);
        }
        self.verify_replay_paths(target.base, target.head).await?;
        let status = self.status().await?;
        let allowed = changes(allowed)?
            .into_iter()
            .map(|(_, path)| path)
            .collect::<HashSet<_>>();
        let mut worktree = Vec::new();
        for (code, path) in changes(&status)? {
            ensure!(allowed.contains(path) && code != "??", Failure::Unresolved);
            if continuing {
                ensure!(
                    matches!(code, "M " | "A " | "D " | "T "),
                    Failure::Unresolved
                );
            }
            if !code.ends_with(' ') {
                worktree.push(self.worktree_content(path).await?);
            }
        }
        let unmerged = self.checked(&["ls-files", "--unmerged", "-z"]).await?;
        let index = self
            .checked(&[
                "diff",
                "--cached",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-ext-diff",
                "-z",
                "--",
            ])
            .await?;
        self.trusted()?;
        Ok(Session {
            id,
            branch: target.branch,
            original: target.head,
            detached,
            stopped,
            state: state.into_bytes(),
            status,
            index,
            unmerged,
            worktree,
        })
    }

    fn parse_state<'a>(&self, dir: &Path, state: &'a str) -> Result<(Target, Uuid, &'a str)> {
        let mut fields = state.splitn(12, '\0');
        let id = Uuid::parse_str(fields.next().context(Failure::Foreign)?)?;
        let oldest = oid(fields.next().context(Failure::Foreign)?)?;
        let upstream = match fields.next().context(Failure::Foreign)? {
            "" => None,
            entry => {
                let (name, tip) = entry.split_once(' ').context(Failure::Foreign)?;
                Some((name.to_owned(), oid(tip)?))
            }
        };
        let allowed = fields.nth(8).context(Failure::Foreign)?;
        let branch = read_file(dir, "head-name")?.trim_end().to_owned();
        ensure!(branch.starts_with("refs/heads/"), Failure::Foreign);
        self.trusted()?;
        let target = Target {
            branch,
            oldest,
            upstream,
            head: oid(read_file(dir, "orig-head")?.trim_end())?,
            base: oid(read_file(dir, "onto")?.trim_end())?,
            worktree: self.git.working_directory.clone(),
            git_dir: self.git.git_directory.clone(),
        };
        Ok((target, id, allowed))
    }

    async fn resume(
        &self,
        session: Session,
        abort: bool,
        authorize: Authorization,
    ) -> Result<Outcome> {
        let current = self.inspect(session.detached, !abort).await?;
        ensure!(current == session, Failure::Changed);
        let dir = self.rebase_dir()?;
        let (target, id, _) = self.parse_state(&dir, std::str::from_utf8(&session.state)?)?;
        let sequence = read_file(&dir, "luma-plan")?;
        self.authorize(authorize).await?;
        self.verify_worktree().await?;
        ensure!(
            self.inspect(session.detached, !abort).await? == session,
            Failure::Changed
        );
        // Inspect awaits several Git processes after reading the sequencer.
        // Re-read its files without yielding before handing it back to Git.
        ensure!(
            self.rebase_dir()? == dir
                && self.plan_files(&dir)? == (sequence.clone(), session.stopped)
                && read_file(&dir, &format!("luma-{}", session.stopped))?.as_bytes()
                    == session.state,
            Failure::Changed
        );
        self.trusted()?;
        let action = if abort { "--abort" } else { "--continue" };
        let completed = self
            .command(&["rebase", action])
            .status()
            .await
            .map_err(|_| Failure::Execution)?
            .success();
        if completed {
            return Ok(Outcome::Completed {
                backup: session.backup(),
                aborted: abort,
            });
        }
        ensure!(!abort, Failure::Execution);
        let session = self
            .record_pause(id, &target, &sequence)
            .await
            .map_err(|_| Failure::Execution)?;
        Ok(Outcome::Paused(session))
    }
}

fn read_file(dir: &Path, name: &str) -> Result<String> {
    let path = dir.join(name);
    ensure!(
        fs::symlink_metadata(&path).is_ok_and(|info| info.is_file() && info.len() <= 1024 * 1024),
        Failure::Foreign
    );
    fs::read_to_string(path).map_err(|_| Failure::Foreign.into())
}

fn changes(status: &str) -> Result<Vec<(&str, &str)>> {
    status
        .split_terminator('\0')
        .map(|entry| {
            let code = entry.get(..2).context(Failure::Unresolved)?;
            let path = entry.get(3..).context(Failure::Unresolved)?;
            ensure!(!path.is_empty(), Failure::Unresolved);
            Ok((code, path))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::GitRepository as _;
    use gpui::TestAppContext;

    struct Repository {
        directory: tempfile::TempDir,
        backend: RealGitRepository,
    }

    impl Repository {
        fn new(cx: &mut TestAppContext, conflict: bool) -> Self {
            cx.executor().allow_parking();
            let directory = tempfile::tempdir().expect("temporary repository");
            let backend = RealGitRepository::new(
                &directory.path().join(".git"),
                None,
                Some("git".into()),
                cx.executor(),
            )
            .expect("backend");
            backend.set_trusted(true);
            let repo = Self { directory, backend };
            repo.git(&["init", "-b", "topic"]);
            repo.git(&["config", "user.name", "example"]);
            repo.git(&["config", "user.email", "test@example.org"]);
            repo.git(&["config", "commit.gpgSign", "false"]);
            repo.git(&["config", "rebase.updateRefs", "true"]);
            repo.git(&["config", "rebase.autoStash", "true"]);
            for label in ["base", "one", "two", "three"] {
                repo.write(if conflict { "shared" } else { label }, label);
                repo.git(&["add", "."]);
                repo.git(&["commit", "-m", label]);
            }
            repo
        }

        fn write(&self, name: &str, content: &str) {
            fs::write(self.directory.path().join(name), content).expect("test file");
        }

        #[allow(clippy::disallowed_methods)]
        fn git(&self, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .current_dir(self.directory.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "")
                .env("GIT_CONFIG_SYSTEM", "")
                .output()
                .expect("test git");
            assert!(
                output.status.success(),
                "{args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .expect("UTF-8 git output")
                .trim_end()
                .to_owned()
        }

        fn head(&self) -> Oid {
            oid(&self.git(&["rev-parse", "HEAD"])).expect("head")
        }

        async fn preview(&self) -> Result<Plan> {
            let request = Request::Preview {
                branch: self.git(&["symbolic-ref", "HEAD"]),
                head: self.head(),
                oldest: oid(&self.git(&["rev-parse", "HEAD~2"]))?,
            };
            let Outcome::Preview(plan) = self.backend.interactive_rebase(request).await? else {
                bail!("expected plan");
            };
            Ok(plan)
        }

        async fn inspect(&self) -> Result<Session> {
            let request = Request::Inspect { head: self.head() };
            let Outcome::Paused(session) = self.backend.interactive_rebase(request).await? else {
                bail!("expected pause");
            };
            Ok(session)
        }

        async fn submit(&self, build: impl FnOnce(Authorization) -> Request) -> Result<Outcome> {
            let (authorize, request) = oneshot::channel::<oneshot::Sender<()>>();
            let (result, ()) =
                futures::join!(self.backend.interactive_rebase(build(authorize)), async {
                    if let Ok(respond) = request.await {
                        respond.send(()).expect("authorization received");
                    }
                });
            result
        }

        async fn start(&self, plan: Plan) -> Result<Outcome> {
            self.submit(|authorize| Request::Start { plan, authorize })
                .await
        }

        async fn resume(&self, session: Session, abort: bool) -> Result<Outcome> {
            self.submit(|authorize| Request::Resume {
                session,
                abort,
                authorize,
            })
            .await
        }

        async fn pause(&self) -> Session {
            let mut plan = self.preview().await.expect("preview");
            plan.steps.first_mut().expect("first").action = Action::Drop;
            let Outcome::Paused(session) = self.start(plan).await.expect("pause") else {
                panic!("expected conflict");
            };
            assert!(
                self.git(&["status", "--porcelain"])
                    .starts_with("UU shared")
            );
            session
        }
    }

    #[gpui::test]
    async fn rebase_reorder_fixup_drop_preserves_backup_and_other_refs(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        let head = repo.head();
        repo.git(&["branch", "unrelated", "HEAD~1"]);
        let other = repo.git(&["rev-parse", "unrelated"]);
        let mut plan = repo.preview().await.expect("preview");
        assert_eq!(
            plan.steps
                .iter()
                .map(|step| step.subject.as_str())
                .collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        plan.steps.reverse();
        plan.steps.get_mut(1).expect("second").action = Action::Fixup;
        plan.steps.last_mut().expect("last").action = Action::Drop;
        let expected_backup = plan.backup();
        let Outcome::Completed { backup, aborted } = repo.start(plan).await.expect("rewrite")
        else {
            panic!("expected completion");
        };
        assert!(!aborted);
        assert_eq!(backup, expected_backup);
        assert_eq!(repo.git(&["rev-parse", &backup]), head.to_string());
        assert_eq!(repo.git(&["rev-parse", "unrelated"]), other);
        assert_eq!(repo.git(&["log", "--format=%s"]), "three\nbase");
        assert_eq!(repo.git(&["ls-files"]), "base\nthree\ntwo");
        assert_eq!(repo.git(&["branch", "--show-current"]), "topic");
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
        assert!(repo.git(&["stash", "list"]).is_empty());
    }

    #[gpui::test]
    async fn rebase_invalid_plan_cancel_and_stale_changes_are_read_only(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        let original = repo.head();
        let plan = repo.preview().await.expect("preview");
        let mut invalid = plan.clone();
        invalid.steps.first_mut().expect("first").action = Action::Fixup;
        assert!(repo.start(invalid).await.is_err());
        let mut missing = plan.clone();
        missing.steps.pop();
        assert!(repo.start(missing).await.is_err());
        let mut duplicate = plan.clone();
        duplicate
            .steps
            .push(plan.steps.first().expect("first").clone());
        assert!(repo.start(duplicate).await.is_err());
        let mut plan = plan;
        plan.steps.reverse();
        let (authorize, cancel) = oneshot::channel();
        drop(cancel);
        assert!(
            repo.backend
                .interactive_rebase(Request::Start {
                    plan: plan.clone(),
                    authorize
                })
                .await
                .is_err()
        );
        repo.write("new", "untracked");
        assert!(repo.start(plan.clone()).await.is_err());
        repo.git(&["add", "new"]);
        assert!(repo.start(plan.clone()).await.is_err());
        assert_eq!(repo.git(&["status", "--porcelain"]), "A  new");
        assert!(repo.git(&["stash", "list"]).is_empty());
        assert_eq!(repo.head(), original);
        repo.git(&["commit", "-m", "next"]);
        assert!(repo.start(plan).await.is_err());
        assert!(repo.git(&["for-each-ref", "refs/luma/"]).is_empty());
    }

    #[gpui::test]
    async fn rebase_protected_published_upstream_and_foreign_operation(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        let mut plan = repo.preview().await.expect("preview");
        plan.steps.reverse();
        repo.backend.set_trusted(false);
        assert!(repo.start(plan.clone()).await.is_err());
        repo.backend.set_trusted(true);
        repo.write(".git/MERGE_HEAD", &repo.head().to_string());
        assert!(repo.start(plan.clone()).await.is_err());
        fs::remove_file(repo.directory.path().join(".git/MERGE_HEAD")).expect("remove fixture");
        repo.git(&["branch", "-m", "main"]);
        assert!(repo.preview().await.is_err());
        repo.git(&["branch", "-m", "topic"]);
        repo.git(&["update-ref", "refs/remotes/other/published", "HEAD~2"]);
        assert!(repo.start(plan.clone()).await.is_err());
        repo.git(&["update-ref", "refs/remotes/other/published", "HEAD~3"]);
        repo.git(&["remote", "add", "other", "."]);
        repo.git(&["branch", "--set-upstream-to=other/published"]);
        assert!(repo.start(plan).await.is_err());
        let mut current = repo.preview().await.expect("local unpublished commits");
        current.steps.reverse();
        repo.git(&["update-ref", "-d", "refs/remotes/other/published"]);
        assert!(repo.start(current).await.is_err());
        assert!(repo.git(&["for-each-ref", "refs/luma/"]).is_empty());
    }

    #[gpui::test]
    async fn rebase_rejects_merge_commits_and_existing_backups(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        let mut plan = repo.preview().await.expect("preview");
        plan.steps.reverse();
        let backup = plan.backup();
        repo.git(&["update-ref", &backup, "HEAD~1"]);
        let prior = repo.git(&["rev-parse", &backup]);
        assert!(repo.start(plan).await.is_err());
        assert_eq!(repo.git(&["rev-parse", &backup]), prior);
        repo.git(&["switch", "-c", "side", "HEAD~1"]);
        repo.git(&["commit", "--allow-empty", "-m", "side"]);
        repo.git(&["switch", "topic"]);
        repo.git(&["merge", "--no-ff", "-m", "merge", "side"]);
        assert!(repo.preview().await.is_err());
    }

    #[gpui::test]
    async fn rebase_paused_can_abort_but_cannot_take_over_another_session(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, true);
        let original = repo.head();
        let session = repo.pause().await;
        assert!(repo.resume(session.clone(), false).await.is_err());
        let todo = ".git/rebase-merge/git-rebase-todo";
        let previous = fs::read_to_string(repo.directory.path().join(todo)).expect("todo");
        repo.write(todo, "break\n");
        assert!(repo.resume(session.clone(), true).await.is_err());
        repo.write(todo, &previous);
        let outcome = repo.resume(session.clone(), true).await.expect("abort");
        assert!(matches!(outcome, Outcome::Completed { aborted: true, .. }));
        assert_eq!(repo.head(), original);
        assert_eq!(repo.git(&["branch", "--show-current"]), "topic");
        assert_eq!(repo.git(&["show", "HEAD:shared"]), "three");
        assert!(repo.resume(session, true).await.is_err());
        assert!(repo.inspect().await.is_err());
    }

    #[gpui::test]
    async fn rebase_start_rechecks_publication_after_authorization(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        let original = repo.head();
        let mut plan = repo.preview().await.expect("preview");
        plan.steps.reverse();
        let (authorize, request) = oneshot::channel();
        let (result, ()) = futures::join!(
            repo.backend
                .interactive_rebase(Request::Start { plan, authorize }),
            async {
                let allow = request.await.expect("authorization requested");
                repo.git(&["update-ref", "refs/remotes/other/new", "HEAD~1"]);
                allow.send(()).expect("authorize");
            }
        );
        assert!(result.is_err());
        assert_eq!(repo.head(), original);
        assert!(repo.git(&["for-each-ref", "refs/luma/"]).is_empty());
    }

    #[gpui::test]
    async fn rebase_abort_rechecks_conflict_contents_even_when_status_matches(
        cx: &mut TestAppContext,
    ) {
        let repo = Repository::new(cx, true);
        repo.pause().await;
        repo.write("shared", "first resolution");
        let session = repo.inspect().await.expect("before confirmation");
        let index = repo.git(&["ls-files", "--stage"]);
        repo.write("shared", "other resolution");
        assert_eq!(repo.git(&["status", "--porcelain"]), "UU shared");
        assert_eq!(repo.git(&["ls-files", "--stage"]), index);
        assert!(repo.resume(session, true).await.is_err());
        assert_eq!(repo.git(&["ls-files", "--stage"]), index);
        assert_eq!(
            fs::read_to_string(repo.directory.path().join("shared")).expect("preserved file"),
            "other resolution"
        );
        let current = repo.inspect().await.expect("still paused");
        assert!(matches!(
            repo.resume(current, true)
                .await
                .expect("abort after reinspection"),
            Outcome::Completed { aborted: true, .. }
        ));
    }

    #[gpui::test]
    async fn rebase_abort_rechecks_unstaged_contents_after_authorization(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, true);
        repo.pause().await;
        repo.write("shared", "staged");
        repo.git(&["add", "shared"]);
        repo.write("shared", "first edit");
        let session = repo.inspect().await.expect("before confirmation");
        let (authorize, request) = oneshot::channel();
        let (result, ()) = futures::join!(
            repo.backend.interactive_rebase(Request::Resume {
                session,
                abort: true,
                authorize
            }),
            async {
                let allow = request.await.expect("authorization requested");
                repo.write("shared", "other edit");
                assert_eq!(repo.git(&["status", "--porcelain"]), "MM shared");
                allow.send(()).expect("authorize");
            }
        );
        assert!(result.is_err());
        assert_eq!(repo.git(&["show", ":shared"]), "staged");
        assert_eq!(
            fs::read_to_string(repo.directory.path().join("shared")).expect("preserved file"),
            "other edit"
        );
        assert!(repo.inspect().await.is_ok());
    }

    #[gpui::test]
    async fn rebase_continue_rechecks_todo_after_authorization(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, true);
        repo.pause().await;
        repo.write("shared", "two");
        repo.git(&["add", "shared"]);
        let session = repo.inspect().await.expect("before confirmation");
        let before = repo.head();
        let (authorize, request) = oneshot::channel();
        let todo = ".git/rebase-merge/git-rebase-todo";
        let (result, ()) = futures::join!(
            repo.backend.interactive_rebase(Request::Resume {
                session,
                abort: false,
                authorize
            }),
            async {
                let allow = request.await.expect("authorization requested");
                repo.write(todo, "break\n");
                allow.send(()).expect("authorize");
            }
        );
        assert!(result.is_err());
        assert_eq!(repo.head(), before);
        assert_eq!(repo.git(&["show", ":shared"]), "two");
        assert_eq!(
            fs::read_to_string(repo.directory.path().join(todo)).expect("unchanged todo"),
            "break\n"
        );
    }

    #[gpui::test]
    async fn rebase_preserves_ignored_files_in_the_replay_range(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, false);
        repo.git(&["rm", "base"]);
        repo.write(".gitignore", "base\ncache\n");
        repo.git(&["add", ".gitignore"]);
        repo.git(&["commit", "-m", "remove base"]);
        let original = repo.head();
        repo.write("cache", "unrelated");
        let mut plan = repo.preview().await.expect("unrelated ignored file");
        plan.steps.last_mut().expect("remove base").action = Action::Drop;
        repo.write("base", "untracked ignored file");
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
        assert!(repo.start(plan.clone()).await.is_err());
        assert_eq!(repo.head(), original);
        assert!(repo.git(&["for-each-ref", "refs/luma/"]).is_empty());
        assert_eq!(
            fs::read_to_string(repo.directory.path().join("base")).expect("local ignored file"),
            "untracked ignored file"
        );
        fs::remove_file(repo.directory.path().join("base")).expect("remove test collision");
        assert!(matches!(
            repo.start(plan).await.expect("rewrite"),
            Outcome::Completed { aborted: false, .. }
        ));
        assert_eq!(
            fs::read_to_string(repo.directory.path().join("cache")).expect("ignored cache"),
            "unrelated"
        );
    }

    #[gpui::test]
    async fn rebase_comment_char_must_not_hide_todo_commands(cx: &mut TestAppContext) {
        for marker in ["p", "f", "d"] {
            let repo = Repository::new(cx, false);
            repo.git(&["config", "core.commentChar", marker]);
            let mut plan = repo.preview().await.expect("preview");
            plan.steps.reverse();
            plan.steps.get_mut(1).expect("fixup").action = Action::Fixup;
            plan.steps.last_mut().expect("drop").action = Action::Drop;
            assert!(matches!(
                repo.start(plan).await.expect("rewrite"),
                Outcome::Completed { aborted: false, .. }
            ));
            assert_eq!(repo.git(&["log", "--format=%s"]), "three\nbase");
            assert_eq!(repo.git(&["ls-files"]), "base\nthree\ntwo");
            assert_eq!(repo.git(&["config", "core.commentChar"]), marker);
        }
    }

    #[gpui::test]
    async fn rebase_continue_revalidates_staged_paths_and_resolution(cx: &mut TestAppContext) {
        let repo = Repository::new(cx, true);
        let original = repo.head();
        let paused = repo.pause().await;
        repo.write("shared", "resolved");
        repo.write("unrelated", "keep me");
        repo.git(&["add", "."]);
        assert!(repo.resume(paused, true).await.is_err());
        assert_eq!(repo.git(&["show", ":unrelated"]), "keep me");
        repo.git(&["rm", "-f", "unrelated"]);
        let inspected = repo.inspect().await.expect("recover after reopening");
        repo.write("shared", "two");
        repo.git(&["add", "shared"]);
        assert!(repo.resume(inspected, false).await.is_err());
        let current = repo.inspect().await.expect("inspect");
        let backup = current.backup();
        assert!(matches!(
            repo.resume(current, false).await.expect("continue"),
            Outcome::Completed { aborted: false, .. }
        ));
        assert_eq!(repo.git(&["rev-parse", &backup]), original.to_string());
        assert_eq!(repo.git(&["log", "--format=%s"]), "three\ntwo\nbase");
        assert_eq!(repo.git(&["branch", "--show-current"]), "topic");
        assert!(repo.git(&["status", "--porcelain"]).is_empty());
    }
}
