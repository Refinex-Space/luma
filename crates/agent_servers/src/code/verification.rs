use super::*;
use futures::{AsyncRead, AsyncReadExt as _};
use project::{java_project::JavaSemanticState, maven::test_run::TestOutcome};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};
use util::{ResultExt as _, process::Child};

type Stamp = (PathBuf, u64, SystemTime);

fn stamp(path: &Path) -> Result<Stamp> {
    let metadata = std::fs::symlink_metadata(path).context("unavailable")?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "restricted"
    );
    Ok((path.to_owned(), metadata.len(), metadata.modified()?))
}

fn installed(name: &str, root: &Path) -> Result<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if name == "mvn"
        && let Some(path) = std::env::var_os("LUMA_IDE_TEST_MAVEN")
    {
        let binary = PathBuf::from(path).canonicalize()?;
        ensure!(!binary.starts_with(root), "restricted");
        return Ok(binary);
    }
    let binary = which::which(name)
        .map_err(|_| anyhow::anyhow!("not_ready"))?
        .canonicalize()?;
    ensure!(
        !binary.starts_with(root)
            && (!cfg!(windows)
                || binary
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))),
        "restricted"
    );
    Ok(binary)
}

fn root(project: &Project, source: &Document, cx: &App) -> Result<PathBuf> {
    let root = project
        .worktree_for_id(source.path.worktree_id, cx)
        .context("stale")?
        .read(cx)
        .abs_path();
    ensure!(!project.fs().is_fake() && root.is_absolute(), "not_ready");
    root.canonicalize().context("stale")
}

struct Running(Option<Child>);
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            child.kill().log_err();
        }
    }
}

async fn collect(mut input: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let count = input.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        if output.len() < limit {
            output.extend_from_slice(&chunk[..count.min(limit - output.len())]);
        }
    }
    Ok(output)
}

fn launch(command: Command) -> Result<Running> {
    let child = Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())
        .map_err(|_| anyhow::anyhow!("launch_failed"))?;
    Ok(Running(Some(child)))
}

async fn run(mut owner: Running, limit: usize) -> Result<(Option<i32>, String, String)> {
    let child = owner.0.as_mut().context("launch_failed")?;
    let out = child.stdout.take().context("launch_failed")?;
    let err = child.stderr.take().context("launch_failed")?;
    let (out, err) = futures::try_join!(collect(out, limit), collect(err, limit))?;
    let status = child.status().await?;
    owner.0.take();
    Ok((
        status.code(),
        String::from_utf8(out).context("binary_output")?,
        String::from_utf8_lossy(&err).into_owned(),
    ))
}

fn test_counts(line: &str) -> Option<(String, TestOutcome)> {
    let counts = line.split_once("Tests run: ")?.1;
    let (total, counts) = counts.split_once(", Failures: ")?;
    let (failures, counts) = counts.split_once(", Errors: ")?;
    let (errors, skipped) = counts.split_once(", Skipped: ")?;
    let total = total.parse::<u32>().ok()?;
    let failures = failures.parse::<u32>().ok()?;
    let errors = errors.parse::<u32>().ok()?;
    let digits = skipped.bytes().take_while(u8::is_ascii_digit).count();
    let (skipped, tail) = skipped.split_at(digits);
    if !tail.is_empty() && !tail.starts_with([',', ' ', '\t']) {
        return None;
    }
    let skipped = skipped.parse::<u32>().ok()?;
    let not_run = skipped.checked_add(failures)?.checked_add(errors)?;
    if not_run > total {
        return None;
    }
    let outcome = if failures != 0 || errors != 0 {
        TestOutcome::Failed
    } else if total == 0 {
        TestOutcome::NoTarget
    } else if skipped == total {
        TestOutcome::AllSkipped
    } else {
        TestOutcome::Passed
    };
    Some((
        format!("Tests run: {total}, Failures: {failures}, Errors: {errors}, Skipped: {skipped}"),
        outcome,
    ))
}

fn test_report(
    text: &str,
    target: &str,
    exit: Option<i32>,
    truncated: bool,
) -> (Option<String>, TestOutcome) {
    let mut summary = None;
    let mut verdict: Option<TestOutcome> = None;
    let mut matched = false;
    let mut mismatch = false;
    // Surefire may print both per-class and module totals. Summing them would
    // double count, and a later module cannot clear an earlier failure.
    for line in text.lines() {
        let counts = line.contains("Tests run: ");
        let class = if counts {
            line.rsplit_once(" - in ")
                .or_else(|| line.rsplit_once(" -- in "))
                .map(|(_, class)| class)
        } else {
            line.strip_prefix("[INFO] Running ")
                .or_else(|| line.strip_prefix("Running "))
        };
        if let Some(class) = class {
            let class = class.trim().split('$').next().unwrap_or_default();
            if class == target {
                matched = true;
            } else {
                mismatch = true;
            }
        }
        if !counts {
            continue;
        }
        let next = if let Some((counts, outcome)) = test_counts(line) {
            if verdict != Some(TestOutcome::Failed) {
                summary = Some(counts);
            }
            outcome
        } else {
            TestOutcome::MissingReport
        };
        verdict = Some(verdict.map_or(next, |previous| previous.merge(next)));
    }
    let mut outcome = verdict.unwrap_or(TestOutcome::MissingReport);
    if mismatch || (!matched && outcome == TestOutcome::Passed) {
        outcome = outcome.merge(TestOutcome::MissingReport);
    }
    if truncated {
        outcome = outcome.merge(TestOutcome::Truncated);
    }
    outcome = match exit {
        Some(0) => outcome,
        Some(_) => TestOutcome::Failed,
        None => outcome.merge(TestOutcome::Cancelled),
    };
    (summary, outcome)
}

fn valid_test(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.split('.').all(|segment| {
            let mut chars = segment.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

pub(super) struct Job {
    root: PathBuf,
    program: Stamp,
    args: Vec<String>,
    inputs: Vec<Stamp>,
    action: String,
    test: Option<TestTarget>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TestTarget {
    path: ProjectPath,
    descriptors: Vec<ProjectPath>,
    class: String,
    source_revision: u64,
    version: JavaSemanticState,
}

impl TestTarget {
    pub(super) fn capture(project: &Project, path: ProjectPath, class: String) -> Self {
        Self {
            source_revision: project.java_source_revision(path.worktree_id),
            version: project.java_semantic_state(path.worktree_id, None),
            descriptors: Vec::new(),
            path,
            class,
        }
    }

    pub(super) fn verify(&self, project: &Project, cx: &App) -> Result<()> {
        let tree = self.path.worktree_id;
        ensure!(
            project.java_source_revision(tree) == self.source_revision
                && project.java_semantic_state(tree, None) == self.version,
            "stale"
        );
        check_path(project, &self.path, false, cx)?;
        for descriptor in &self.descriptors {
            check_path(project, descriptor, false, cx)?;
        }
        Ok(())
    }
}

impl Job {
    pub(super) fn proof(&self) -> Option<semantic::Proof> {
        self.test.clone().map(semantic::Proof::Test)
    }

    pub(super) fn new(
        project: &Project,
        source: &Document,
        request: &Request,
        cx: &App,
    ) -> Result<Self> {
        let root = root(project, source, cx)?;
        let tree = project
            .worktree_for_id(source.path.worktree_id, cx)
            .context("stale")?;
        let tree = tree.read(cx);
        let mut inputs = Vec::new();
        let mut test = None;
        let (name, args) = if root.join("pom.xml").is_file() {
            let mut args = vec!["-o".into(), "-B".into(), "-Dstyle.color=never".into()];
            let mut found = 0;
            let mut target = None;
            if request.action == "test" {
                let value = request.value.as_deref().context("missing_value")?;
                ensure!(valid_test(value), "invalid_arguments");
                let file = value.rsplit('.').next().context("invalid_arguments")?;
                target = Some(format!("/{file}.java"));
                args.extend([
                    "-Dsurefire.failIfNoSpecifiedTests=false".to_string(),
                    format!("-Dtest={value}"),
                ]);
            }
            args.push(if request.action == "test" {
                "test".into()
            } else {
                "compile".into()
            });
            let mut descriptors = Vec::new();
            for entry in tree.files(false, 0) {
                let relative = entry.path.as_unix_str();
                let candidate = target
                    .as_ref()
                    .is_some_and(|file| relative.ends_with(file) && relative.contains("src/test/"));
                if candidate {
                    found += 1;
                    let selector = request.value.as_deref().context("missing_value")?;
                    let class = relative
                        .rsplit_once("src/test/java/")
                        .and_then(|(_, path)| path.strip_suffix(".java"))
                        .map(|path| path.replace('/', "."))
                        .filter(|class| valid_test(class))
                        .context("ambiguous_target")?;
                    ensure!(
                        !selector.contains('.') || selector == class,
                        "ambiguous_target"
                    );
                    test = Some(TestTarget::capture(
                        project,
                        ProjectPath {
                            worktree_id: tree.id(),
                            path: entry.path.clone(),
                        },
                        class,
                    ));
                }
                if candidate || relative == "pom.xml" || relative.ends_with("/pom.xml") {
                    let path = ProjectPath {
                        worktree_id: tree.id(),
                        path: entry.path.clone(),
                    };
                    check_path(project, &path, false, cx)?;
                    if !candidate {
                        descriptors.push(path.clone());
                    }
                    let absolute = project.absolute_path(&path, cx).context("stale")?;
                    inputs.push(stamp(&absolute)?);
                    ensure!(inputs.len() <= 200, "too_large");
                }
            }
            if let Some(target) = &mut test {
                target.descriptors = descriptors;
            }
            ensure!(target.is_none() || found > 0, "no_target");
            ensure!(
                inputs
                    .iter()
                    .any(|(path, _, _)| path == &root.join("pom.xml"))
                    && (target.is_none() || found == 1),
                "ambiguous_target"
            );
            for name in [
                ".mvn/extensions.xml",
                ".mvn/maven.config",
                ".mvn/jvm.config",
            ] {
                let path = root.join(name);
                if path.try_exists()? {
                    ensure!(path.canonicalize()? == path, "restricted");
                    inputs.push(stamp(&path)?);
                }
            }
            ("mvn", args)
        } else if request.action == "build" && root.join("tsconfig.json").is_file() {
            inputs.push(stamp(&root.join("tsconfig.json"))?);
            (
                "tsc",
                vec![
                    "--noEmit".into(),
                    "--pretty".into(),
                    "false".into(),
                    "--project".into(),
                    "tsconfig.json".into(),
                ],
            )
        } else {
            bail!("unsupported")
        };
        inputs.sort();
        let program = stamp(&installed(name, &root)?)?;
        Ok(Self {
            root,
            program,
            args,
            inputs,
            action: request.action.clone(),
            test,
        })
    }

    pub(super) fn preview(&self) -> String {
        format!(
            "{} {}\n{} · {}\n{}",
            self.program.0.display(),
            self.args.join(" "),
            ui::t("Working directory"),
            self.root.display(),
            ui::t("This runs project code against saved files. Unsaved changes are not included.")
        )
    }

    pub(super) fn validate(&self, project: &Project, source: &Document, cx: &App) -> Result<()> {
        let value = self
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("-Dtest="))
            .map(str::to_owned);
        let now = Self::new(
            project,
            source,
            &Request {
                action: self.action.clone(),
                reference: None,
                value,
            },
            cx,
        )?;
        ensure!(
            self.root == now.root
                && self.inputs == now.inputs
                && self.program == now.program
                && self.test == now.test
                && self.args == now.args,
            "stale"
        );
        Ok(())
    }

    pub(super) fn start(self, cx: &mut App) -> Task<Result<Value>> {
        let mut command = Command::new(&self.program.0);
        command.env_clear().current_dir(&self.root).args(&self.args);
        for key in [
            "HOME",
            "USERPROFILE",
            "SystemRoot",
            "JAVA_HOME",
            "TMPDIR",
            "TEMP",
            "LANG",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let dirs = std::env::var_os("PATH")
            .context("missing_path")
            .and_then(|paths| {
                std::env::join_paths(std::env::split_paths(&paths).filter(|path| {
                    path.is_absolute()
                        && path
                            .canonicalize()
                            .is_ok_and(|absolute| !absolute.starts_with(&self.root))
                }))
                .map_err(anyhow::Error::from)
            });
        let Ok(dirs) = dirs else {
            return Task::ready(Err(anyhow::anyhow!("missing_path")));
        };
        command.env("PATH", dirs).env("MAVEN_SKIP_RC", "1");
        #[cfg(any(test, feature = "test-support"))]
        if let Some(repository) = std::env::var_os("LUMA_IDE_TEST_REPOSITORY") {
            let repo = PathBuf::from(repository);
            if let Some(home) = repo.parent().and_then(Path::parent) {
                command.env("MAVEN_OPTS", format!("-Duser.home={}", home.display()));
            }
        }
        // Keep process creation in the same foreground turn as approval and
        // input validation. Dropping even an unpolled future kills this process.
        let task = match launch(command) {
            Ok(task) => task,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |_| {
            const LIMIT: usize = 256 * 1024;
            let (exit, output, error) = run(task, LIMIT + 1).await?;
            let text = format!("{output}\n{error}");
            let truncated = output.len() > LIMIT || error.len() > LIMIT;
            // Only return local stack locations and aggregate counts. Task output
            // may include user code, environment values or the contents of a test.
            let mut sites = BTreeSet::new();
            for line in text.lines() {
                if let Some((_, location)) = line.rsplit_once('(')
                    && let Some((name, row)) = location.trim_end_matches(')').split_once(':')
                    && name.ends_with(".java")
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.$".contains(&c))
                    && let Ok(row) = row.parse::<u32>()
                    && row > 0
                    && sites.len() < 16
                {
                    sites.insert((name.to_owned(), row));
                }
            }
            let mut data = json!({"source":"IDE","savedFilesOnly":true,"exitCode":exit,"success":exit==Some(0),
                "tests":null,"frames":sites,"truncated":truncated});
            if let Some(target) = self.test {
                let (summary, outcome) = test_report(&text, &target.class, exit, truncated);
                let stale = self.inputs.iter().any(|input| stamp(&input.0).as_ref().ok() != Some(input));
                data["target"] = json!(target.class);
                data["sourceRevision"] = json!(target.source_revision);
                data["projectVersion"] = json!(target.version);
                data["tests"] = json!(summary);
                data["outcome"] = json!(outcome);
                data["stale"] = json!(stale);
                data["success"] = json!(!stale && outcome == TestOutcome::Passed);
            }
            Ok(data)
        })
    }
}

pub(super) async fn failure_sites(
    session: &Session,
    source: &Document,
    data: &mut Value,
    locations: &mut Vec<Document>,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    let Some(rows) = data.as_object_mut().and_then(|data| data.remove("frames")) else {
        return Ok(());
    };
    for row in rows.as_array().into_iter().flatten() {
        let Some(file) = row[0].as_str() else {
            continue;
        };
        let Some(line) = row[1]
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
            .and_then(|line| line.checked_sub(1))
        else {
            continue;
        };
        let target = cx.update(|cx| -> Result<_> {
            let project = session.project(cx)?;
            ensure!(session.0.tasks.get(), "revoked");
            source.validate(project.read(cx), false, true, cx)?;
            let tree = project
                .read(cx)
                .worktree_for_id(source.path.worktree_id, cx)
                .context("stale")?;
            let tree = tree.read(cx);
            let mut matches = tree
                .files(false, 0)
                .filter(|item| item.path.as_unix_str().rsplit('/').next() == Some(file));
            let Some(entry) = matches.next() else {
                return Ok(None);
            };
            if matches.next().is_some() {
                return Ok(None);
            }
            let path = ProjectPath {
                worktree_id: tree.id(),
                path: entry.path.clone(),
            };
            drop(matches);
            // A project can print arbitrary stack traces. Resolve only a unique
            // local Java source, never a path or a URL supplied by its output.
            if !path.path.as_unix_str().split('/').any(|part| part == "src")
                || check_path(project.read(cx), &path, false, cx).is_err()
            {
                return Ok(None);
            }
            let open = project.update(cx, |project, cx| project.open_buffer(path.clone(), cx));
            Ok(Some((path, open)))
        })?;
        let Some((path, open)) = target else { continue };
        let Ok(buffer) = open.await else { continue };
        cx.update(|cx| -> Result<()> {
            let project = session.project(cx)?;
            let current = buffer.read(cx);
            if current.is_dirty() || line > current.max_point().row {
                return Ok(());
            }
            let start = current.point_to_offset(text::Point::new(line, 0));
            let document = Document::capture(project.read(cx), &buffer, start..start, false, cx)?;
            if document.path == path && document.excerpt(cx).is_ok() {
                locations.push(document);
            }
            Ok(())
        })?;
    }
    if let Some(revision) = data["sourceRevision"].as_u64() {
        cx.update(|cx| -> Result<()> {
            let project = session.project(cx)?;
            let project = project.read(cx);
            let tree = source.path.worktree_id;
            if revision != project.java_source_revision(tree)
                || data["projectVersion"] != json!(project.java_semantic_state(tree, None))
            {
                data["stale"] = json!(true);
                data["success"] = json!(false);
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) fn paused(
    project: &Entity<Project>,
    source: &Document,
    cx: &mut App,
) -> Result<semantic::Semantic> {
    use project::debugger::session::ThreadStatus;
    let mut locations = Vec::new();
    let store = project.read(cx).dap_store();
    let sessions = store.read(cx).sessions().cloned().collect::<Vec<_>>();
    for session in sessions {
        if !session.read(cx).any_stopped_thread()
            || session.read(cx).active_snapshot_index().is_some()
        {
            continue;
        }
        let frames = session.update(cx, |session, cx| {
            session
                .threads(cx)
                .into_iter()
                .filter(|(_, state)| *state == ThreadStatus::Stopped)
                .filter_map(|(thread, _)| {
                    session
                        .stack_frames(thread.id.into(), cx)
                        .ok()?
                        .into_iter()
                        .next()
                })
                .collect::<Vec<_>>()
        });
        for frame in frames {
            let Some(path) = frame.dap.source.and_then(|location| location.path) else {
                continue;
            };
            let Some(target) = project
                .read(cx)
                .project_path_for_absolute_path(Path::new(&path), cx)
            else {
                continue;
            };
            if target != source.path {
                continue;
            }
            let row = frame.dap.line.saturating_sub(1) as u32;
            if row <= source.buffer.read(cx).max_point().row {
                let start = source
                    .buffer
                    .read(cx)
                    .point_to_offset(text::Point::new(row, 0));
                locations.push((source.buffer.clone(), start..start));
            }
        }
    }
    ensure!(locations.len() == 1, "not_ready");
    Ok(semantic::Semantic {
        data: json!({"source":"IDE","paused":true,"variables":false}),
        locations,
        ..Default::default()
    })
}

pub(super) fn git_access(
    project: &Project,
    source: &Document,
    diff: bool,
    cx: &App,
) -> Result<PathBuf> {
    let enabled = project::project_settings::ProjectSettings::get(Some((&source.path).into()), cx)
        .git
        .enabled;
    ensure!(enabled.status && (!diff || enabled.diff), "restricted");
    let root = root(project, source, cx)?;
    let git = project.git_store().read(cx);
    let (repo, _) = git
        .repository_and_path_for_project_path(&source.path, cx)
        .context("not_ready")?;
    let tracked = repo.read(cx).snapshot().work_directory_abs_path;
    ensure!(tracked.canonicalize()? == root, "different_project");
    ensure!(root.join(".git").try_exists()?, "not_ready");
    Ok(root)
}

pub(super) fn inspect(
    project: Entity<Project>,
    source: &Document,
    action: &str,
    cx: &mut App,
) -> Task<Result<semantic::Semantic>> {
    if action == "debug" {
        return Task::ready(paused(&project, source, cx));
    }
    let diff = action == "diff";
    let root = git_access(project.read(cx), source, diff, cx);
    let path = source.path.path.as_unix_str().to_owned();
    let dirty = source.buffer.read(cx).is_dirty();
    cx.spawn(async move |_| {
        let root = root?;
        let program = installed("git", &root)?;
        let read = async |args: &[&str]| -> Result<String> {
            let mut command = Command::new(&program);
            command
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&root)
                .args(["--no-pager", "--no-optional-locks", "--literal-pathspecs", "-c", "core.fsmonitor=false"])
                .args(args);
            let (exit, out, _) = run(launch(command)?, 12000).await?;
            ensure!(exit == Some(0) && out.len() < 12000 && !sensitive(&out), "not_ready");
            Ok(out)
        };
        // Even a read-only status query may run repository-defined clean filters.
        let mut filters = Command::new(&program);
        filters.env_clear().env("GIT_CONFIG_NOSYSTEM", "1").current_dir(&root).args([
            "--no-pager",
            "config",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process)$",
        ]);
        let (exit, _, _) = run(launch(filters)?, 128).await?;
        ensure!(exit == Some(1), "restricted");
        let status = read(&["status", "--porcelain=v1", "--branch", "--ignore-submodules=all", "--", &path]).await?;
        let mut data =
            json!({"source":"IDE","worktree":root.file_name().and_then(|n|n.to_str()),"status":status,"unsaved":dirty,"scope":"selected file","origin":"unknown"});
        if diff {
            data["staged"] = read(&["diff", "--no-ext-diff", "--no-textconv", "--ignore-submodules=all", "--cached", "--", &path])
                .await?
                .into();
            data["unstaged"] = read(&["diff", "--no-ext-diff", "--no-textconv", "--ignore-submodules=all", "--", &path])
                .await?
                .into();
        }
        Ok(semantic::Semantic { data, ..Default::default() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_cannot_leak_output_or_claim_success_for_skipped_tests() {
        let valid = "Tests run: 2, Failures: 0, Errors: 0, Skipped: 0";
        assert_eq!(
            test_counts(&format!("[INFO] {valid}, Time elapsed: sample")),
            Some((valid.to_string(), TestOutcome::Passed))
        );
        assert!(matches!(
            test_counts("Tests run: 2, Failures: 1, Errors: 0, Skipped: 0"),
            Some((_, TestOutcome::Failed))
        ));
        for (line, outcome) in [
            (
                "Tests run: 0, Failures: 0, Errors: 0, Skipped: 0",
                TestOutcome::NoTarget,
            ),
            (
                "Tests run: 1, Failures: 0, Errors: 0, Skipped: 1",
                TestOutcome::AllSkipped,
            ),
        ] {
            assert_eq!(test_counts(line), Some((line.to_owned(), outcome)));
            assert_eq!(test_report(line, "Demo", Some(0), false).1, outcome);
        }
        for line in [
            "Tests run: arbitrary content",
            "Tests run: 1, Failures: 9, Errors: 0, Skipped: 0",
        ] {
            assert!(test_counts(line).is_none());
        }
    }
    #[test]
    fn incomplete_or_mixed_test_reports_cannot_clear_an_earlier_failure() {
        let failed = "Tests run: 2, Failures: 1, Errors: 0, Skipped: 0";
        let success = "Tests run: 1, Failures: 0, Errors: 0, Skipped: 0";
        let mixed = format!("{failed}\n{success}");
        assert_eq!(
            test_report(&mixed, "Demo", Some(0), false),
            (Some(failed.to_string()), TestOutcome::Failed)
        );
        assert_eq!(
            test_report(&mixed, "Demo", None, true).1,
            TestOutcome::Failed
        );
        assert_eq!(
            test_report("", "Demo", Some(0), false).1,
            TestOutcome::MissingReport
        );
        assert_eq!(
            test_report(success, "Demo", Some(0), false).1,
            TestOutcome::MissingReport
        );
        let passing = format!(
            "[INFO] Running Demo\n[INFO] {success}, Time elapsed: 0.1 s -- in Demo\n{success}"
        );
        for (exit, truncated, expected) in [
            (Some(0), false, TestOutcome::Passed),
            (Some(0), true, TestOutcome::Truncated),
            (Some(1), false, TestOutcome::Failed),
            (None, false, TestOutcome::Cancelled),
        ] {
            assert_eq!(
                test_report(&passing, "Demo", exit, truncated),
                (Some(success.into()), expected)
            );
        }
        assert_eq!(
            test_report(&passing, "Other", Some(0), false).1,
            TestOutcome::MissingReport
        );
    }

    #[test]
    fn malformed_count_suffix_cannot_prove_success() {
        let row = "Tests run: 1, Failures: 0, Errors: 0, Skipped: 0broken";
        assert!(test_counts(row).is_none());
        assert_eq!(
            test_report(
                &format!("[INFO] Running Demo\n{row}"),
                "Demo",
                Some(0),
                false
            )
            .1,
            TestOutcome::MissingReport
        );
    }

    #[test]
    fn test_names_never_accept_flags_or_shell_syntax() {
        assert!(valid_test("shop.OrderServiceTest"));
        for value in [
            "", "..", "-Dtest=X", ";echo", "X/*", "X$y", "X#method", "a b", "X,Other", "../X",
        ] {
            assert!(!valid_test(value));
        }
    }
}
