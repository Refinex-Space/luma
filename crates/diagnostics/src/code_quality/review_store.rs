use super::{
    QualityService,
    inspections::{self, Origin},
    panel,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Task};
use project::java_quality::{Batch, Evidence, Finding, Input, QualityReport, Site, Tool};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};
use text::{PointUtf16, Unclipped};
use util::ResultExt as _;

#[derive(Default)]
pub(super) struct State {
    active: bool,
    stale: bool,
    scanned: bool,
    imported: BTreeSet<PathBuf>,
    batch: Option<Arc<Batch>>,
    scan: Option<Task<()>>,
    publishing: Option<Task<()>>,
    stop: Arc<AtomicBool>,
    snapshot: Option<Arc<QualityReport>>,
    status: String,
    awaiting_sonar: bool,
}

impl State {
    pub(super) fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.scan = None;
        self.publishing = None;
        self.awaiting_sonar = false;
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stale() -> &'static str {
    ui::t("Quality inputs changed. Refresh the review.")
}

fn sonar_version() -> Option<String> {
    static VERSION: LazyLock<Option<String>> = LazyLock::new(|| {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tooling/code_quality/components.json"
        ))
        .ok()?;
        manifest
            .as_array()?
            .iter()
            .find(|entry| entry["artifactId"] == "sonar-java-plugin")?["version"]
            .as_str()
            .map(str::to_owned)
    });
    VERSION.clone()
}

struct SonarContext {
    kind: String,
    fixes: usize,
    impacts: String,
}

fn live_groups(
    path: &Path,
    module: &str,
    report: &inspections::Report,
    servers: &BTreeMap<lsp::LanguageServerId, String>,
    degraded: bool,
    sonar: &[SonarContext],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for group in &report.groups {
        let mut evidence = Vec::new();
        let mut range = None;
        let mut security = false;
        for issue in group.iter().filter(|ev| !ev.disabled) {
            let (tool, version) = match issue.origin {
                Origin::Jdt { server, .. } => (Tool::Jdt, servers.get(&server).cloned()),
                Origin::Sonar { .. } => (Tool::Sonar, sonar_version()),
            };
            let scope = if tool == Tool::Jdt {
                ui::t("Compiler diagnostics")
            } else if degraded {
                ui::t("Partial classpath")
            } else {
                ui::t("Local Java analysis")
            };
            let mut proof = Evidence::live(
                tool,
                &issue.rule,
                &issue.original_level,
                &issue.message,
                scope,
                version,
            );
            let [row, column, end, last] = issue.range;
            proof.detail.push(format!(
                "{}:{}–{}:{}",
                row.saturating_add(1),
                column.saturating_add(1),
                end.saturating_add(1),
                last.saturating_add(1)
            ));
            if let Origin::Sonar { index, .. } = issue.origin
                && let Some(details) = sonar.get(index)
            {
                security |= matches!(details.kind.as_str(), "VULNERABILITY" | "SECURITY_HOTSPOT")
                    || details
                        .impacts
                        .split_whitespace()
                        .any(|impact| impact == "SECURITY");
                if !details.kind.is_empty() {
                    proof.detail.push(details.kind.clone());
                }
                if !details.impacts.is_empty() {
                    proof.detail.push(details.impacts.clone());
                }
                if details.fixes > 0 {
                    proof
                        .detail
                        .push(format!("{} · {}", ui::t("Quick fixes"), details.fixes));
                }
            }
            if !issue.related.is_empty() {
                proof.detail.push(format!(
                    "{} · {}",
                    ui::t("Related locations"),
                    issue.related.len()
                ));
            }
            evidence.push(proof);
            range = Some(issue.range);
        }
        if let Some(range) = range
            && let Some(mut finding) = Finding::live(
                Site {
                    path: path.to_owned(),
                    range,
                },
                module.to_owned(),
                evidence,
            )
        {
            if security && !matches!(finding.category, project::java_quality::Category::Privacy) {
                finding.category = project::java_quality::Category::Security;
            }
            finding.uncertain =
                degraded && finding.evidence.iter().any(|ev| ev.tool == Tool::Sonar);
            findings.push(finding);
        }
    }
    findings
}

impl QualityService {
    fn review_input(&self, cx: &mut App) -> Result<Input> {
        if let Some(message) = self.blocked(cx) {
            anyhow::bail!("{message}");
        }
        self.project.update(cx, |project, cx| {
            let local = self
                .policy
                .local
                .iter()
                .map(|(id, directory, options)| (*id, directory.clone(), options.config.clone()))
                .collect();
            project.java_quality_input(self.policy.user.config.clone(), local, cx)
        })
    }

    pub(super) fn review_snapshot(&self, cx: &App) -> Option<Arc<QualityReport>> {
        if self.blocked(cx).is_some()
            || self
                .review
                .batch
                .as_ref()
                .is_some_and(|batch| !batch.current(self.project.read(cx), cx))
        {
            return None;
        }
        self.review.snapshot.clone()
    }

    pub(super) fn review_running(&self) -> bool {
        self.review.scan.is_some() || self.review.publishing.is_some() || self.review.awaiting_sonar
    }

    pub(super) fn review_status(&self) -> &str {
        if self.review.awaiting_sonar {
            &self.status
        } else {
            &self.review.status
        }
    }

    pub(super) fn show_review(&mut self, cx: &mut Context<Self>) {
        if self.blocked(cx).is_some() {
            return;
        }
        self.load_inspections(cx);
        self.review.active = true;
        if self.review.snapshot.is_none() && !self.review_running() {
            self.publish_review(cx);
        }
    }

    pub(super) fn publish_review(&mut self, cx: &mut Context<Self>) {
        if !self.review.active
            || self.blocked(cx).is_some()
            || self.review.scan.is_some()
            || self.review.stale
            || self.review.awaiting_sonar
        {
            return;
        }
        let batch = self.review.batch.clone();
        let mut servers = BTreeMap::new();
        let project = self.project.read(cx);
        let store = project.lsp_store().read(cx);
        let mut files = Vec::new();
        for (path, report) in &self.java.files {
            let Some((location, root, _)) = self.config(path, cx) else {
                continue;
            };
            for entry in report.groups.iter().flatten() {
                if let Origin::Jdt { server, .. } = entry.origin
                    && !servers.contains_key(&server)
                    && let Some(version) = store
                        .language_server_for_id(server)
                        .and_then(|server| server.version())
                {
                    servers.insert(server, version.to_string());
                }
            }
            let module = batch
                .as_ref()
                .and_then(|batch| batch.module(path))
                .map(str::to_owned)
                .or_else(|| {
                    project
                        .java_project(location.worktree_id)?
                        .snapshot()?
                        .modules()
                        .filter(|module| path.starts_with(&module.directory))
                        .max_by_key(|module| module.directory.components().count())?
                        .name
                        .clone()
                })
                .unwrap_or_else(|| {
                    root.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            let degraded = self
                .results
                .get(path)
                .is_some_and(|file| file.degraded.is_some());
            let sonar = self
                .results
                .get(path)
                .map(|file| {
                    file.issues
                        .iter()
                        .map(|issue| SonarContext {
                            kind: issue.kind.clone(),
                            fixes: issue.fixes.len(),
                            impacts: issue.impacts.clone(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            files.push((path.clone(), module, report.clone(), degraded, sonar));
        }
        self.review.publishing = Some(cx.spawn(async move |service, cx| {
            let next = cx
                .background_spawn(async move {
                    let mut findings = Vec::new();
                    for (path, module, report, degraded, sonar) in files {
                        findings.extend(live_groups(
                            &path, &module, &report, &servers, degraded, &sonar,
                        ));
                    }
                    let empty = QualityReport::default();
                    Arc::new(
                        batch
                            .as_deref()
                            .map(|b| &b.report)
                            .unwrap_or(&empty)
                            .combine(findings),
                    )
                })
                .await;
            service
                .update(cx, |this, cx| {
                    this.review.publishing = None;
                    if this.blocked(cx).is_none() {
                        this.review.snapshot = Some(next);
                    }
                    cx.notify();
                })
                .log_err();
        }));
    }

    pub(super) fn invalidate_review(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.review.active {
            return;
        }
        if self.review.imported.contains(path)
            || self.review.batch.as_ref().is_some_and(|b| b.watches(path))
            || self.review.scan.is_some() && path.extension().is_some_and(|value| value == "java")
        {
            self.review.stale = true;
            self.review.stop();
            self.review.snapshot = None;
            self.review.status = stale().to_string();
            cx.notify();
        }
    }

    pub(super) fn change_review_policy(&mut self, policy: super::Policy, cx: &mut Context<Self>) {
        // A user rule toggle can reapply a previously requested review. Changes
        // to roots, report lists or visibility must never grant a new read.
        let mut previous = self.policy.clone();
        previous
            .user
            .config
            .rules
            .clone_from(&policy.user.config.rules);
        let reapply = self.review.active && self.review.batch.is_some() && previous == policy;
        let imported = std::mem::take(&mut self.review.imported);
        let scanned = self.review.scanned;
        self.policy = policy;
        self.reconfigure(cx);
        if reapply && self.blocked(cx).is_none() {
            self.review.imported = imported;
            self.review.scanned = scanned;
            self.refresh_review(cx);
        }
    }

    pub(super) fn close_review(&mut self) {
        self.review = State::default();
    }

    pub(super) fn reset_review(&mut self, cx: &mut Context<Self>) {
        let active = self.review.active;
        self.review = Default::default();
        self.review.active = active;
        if active {
            cx.notify();
        }
    }

    pub(super) fn cancel_review(&mut self, cx: &mut Context<Self>) {
        self.cancel(cx);
        self.review.status = ui::t("Stopped").to_owned();
        cx.notify();
    }

    pub(super) fn finish_review(&mut self, cx: &mut Context<Self>) {
        if self.review.awaiting_sonar {
            self.review.awaiting_sonar = false;
            self.review.status = self.status.clone();
            self.publish_review(cx);
        }
    }

    pub(super) fn scan_review(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.start_review(None, true, cx) {
            self.review.status = error.to_string();
            cx.notify();
        }
    }

    pub(super) fn refresh_review(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.start_review(None, false, cx) {
            self.review.status = error.to_string();
            cx.notify();
        }
    }

    pub(super) fn import_review(&mut self, path: PathBuf, cx: &mut Context<Self>) -> Result<()> {
        self.start_review(Some(path), false, cx)
    }

    fn start_review(
        &mut self,
        path: Option<PathBuf>,
        scan: bool,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let input = self.review_input(cx)?;
        let mut requested = self.review.imported.clone();
        if let Some(path) = path {
            ensure!(
                input.accepts_report(&path),
                "{}",
                ui::t("Select a local XML or JSON report inside the trusted worktree.")
            );
            requested.insert(path);
            ensure!(
                requested.len() <= 64,
                "{}",
                ui::t("Select at most 64 reports per workspace.")
            );
        }
        let scan_sources = scan || self.review.scanned;
        let previous = self.review.batch.clone();
        self.review.stop();
        self.review.active = true;
        self.review.snapshot = None;
        self.review.imported = requested.clone();
        self.review.status = ui::t("Reading local Java reports…").into();
        let cancel = Arc::new(AtomicBool::new(false));
        self.review.stop = cancel.clone();
        let prepare = scan.then(|| self.prepare_discovery(&super::Scope::Workspace, None, cx));
        self.review.scan = Some(cx.spawn(async move |service, cx| {
            let task = cancel.clone();
            let result = async {
                let (input, complete) = if let Some(prepare) = prepare {
                    let complete = prepare.await?;
                    let input = service.update(cx, |this, cx| {
                        ensure!(
                            !task.load(Ordering::Acquire)
                                && Arc::ptr_eq(&task, &this.review.stop)
                                && this.policy.current_roots(this.project.read(cx), cx),
                            "{}",
                            stale()
                        );
                        this.review_input(cx)
                    })??;
                    (input, complete)
                } else {
                    (input, true)
                };
                cx.background_spawn(async move {
                    let mut batch = input.run(
                        previous.as_deref(),
                        &requested,
                        scan_sources,
                        scan_sources,
                        &task,
                    )?;
                    batch.report.omitted += usize::from(!complete);
                    anyhow::Ok(batch)
                })
                .await
            }
            .await;
            service
                .update(cx, |this, cx| {
                    if cancel.load(Ordering::Acquire) || !Arc::ptr_eq(&cancel, &this.review.stop) {
                        return;
                    }
                    this.review.scan = None;
                    match result {
                        Ok(batch)
                            if this.blocked(cx).is_none()
                                && batch.current(this.project.read(cx), cx) =>
                        {
                            let batch = Arc::new(batch);
                            this.review.batch = Some(batch.clone());
                            this.review.scanned = scan_sources;
                            this.review.stale = false;
                            this.review.status = ui::t("Ready").into();
                            if scan {
                                let mut files = batch
                                    .sources()
                                    .filter(|path| {
                                        path.extension().is_some_and(|ext| ext == "java")
                                            && (!this.results.contains_key(*path)
                                                || batch.changed.contains(*path))
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                files.extend(
                                    this.tracked
                                        .values()
                                        .filter(|(path, _)| {
                                            path.extension().is_some_and(|ext| ext == "java")
                                                && !this.results.contains_key(path)
                                        })
                                        .map(|(path, _)| path.clone()),
                                );
                                if !files.is_empty() {
                                    this.review.awaiting_sonar = true;
                                    let limit = this.analysis_limit();
                                    this.enqueue(files, limit, false, cx);
                                }
                            }
                            this.publish_review(cx);
                        }
                        Ok(_) => this.review.status = stale().into(),
                        Err(error) => this.review.status = error.to_string(),
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
        Ok(())
    }

    pub(super) fn set_review_rule(&mut self, key: String, enabled: bool, cx: &mut Context<Self>) {
        let known = self.review_snapshot(cx).is_some_and(|snapshot| {
            snapshot
                .findings
                .iter()
                .flat_map(|row| &row.evidence)
                .any(|e| e.tool != Tool::Jdt && e.rule == key)
        });
        if self.blocked(cx).is_some()
            || !project::java_quality::configurable_rule(&key)
            || !(known || enabled && panel::disabled_rules(cx).any(|rule| rule == key))
        {
            return;
        }
        let fs = self.project.read(cx).fs().clone();
        let result = settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
            panel::update_rule(settings, key, enabled)
        });
        cx.spawn(async move |service, cx| {
            if !matches!(result.await, Ok(Ok(()))) {
                service
                    .update(cx, |service, cx| {
                        service.review.status =
                            ui::t("Could not save rule. Check your user settings file.").to_owned();
                        cx.notify();
                    })
                    .log_err();
            }
        })
        .detach();
    }

    fn is_review(&self, report: &Arc<QualityReport>, cx: &App) -> Result<()> {
        ensure!(
            self.review_snapshot(cx)
                .is_some_and(|current| Arc::ptr_eq(&current, report)),
            "{}",
            stale()
        );
        Ok(())
    }

    pub(super) fn open_review(
        &mut self,
        report: Arc<QualityReport>,
        row: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<project::Location>> {
        cx.spawn(async move |service, cx| {
            let finding = report.findings.get(row).context(stale())?;
            let site = finding.site.as_ref().context(stale())?;
            let disk = finding
                .evidence
                .iter()
                .any(|ev| !matches!(ev.tool, Tool::Sonar | Tool::Jdt));
            let validate = |this: &QualityService, cx: &App| -> Result<_> {
                this.is_review(&report, cx)?;
                let location = this
                    .project
                    .read(cx)
                    .project_path_for_absolute_path(&site.path, cx)
                    .context(stale())?;
                let entry = this
                    .project
                    .read(cx)
                    .entry_for_path(&location, cx)
                    .context(stale())?;
                ensure!(
                    entry.is_file()
                        && !entry.is_ignored
                        && !entry.is_external
                        && !entry.is_private
                        && !entry.is_fifo
                        && entry.canonical_path.is_none(),
                    "{}",
                    stale()
                );
                Ok(location)
            };
            if disk {
                let (batch, input) = service.update(cx, |this, cx| {
                    validate(this, cx)?;
                    anyhow::Ok((this.review.batch.clone(), this.review_input(cx)))
                })??;
                if let Some(batch) = batch {
                    let input = input?;
                    let target = site.clone();
                    cx.background_spawn(async move { batch.validate(&input, &target) })
                        .await?;
                } else {
                    ensure!(cfg!(test), "{}", stale());
                }
            }
            let buffer = service
                .update(cx, |this, cx| {
                    let location = validate(this, cx)?;
                    anyhow::Ok(this.project.update(cx, |p, cx| p.open_buffer(location, cx)))
                })??
                .await?;
            service.update(cx, |this, cx| {
                validate(this, cx)?;
                let document = buffer.read(cx);
                ensure!(
                    super::buffer_path(document, cx).as_ref() == Some(&site.path)
                        && !document.has_conflict()
                        && (!disk || !document.is_dirty()),
                    "{}",
                    stale()
                );
                let [line, column, end, last] = site.range;
                let start = PointUtf16::new(line, column);
                let end = PointUtf16::new(end, last);
                ensure!(
                    start <= end
                        && document.clip_point_utf16(Unclipped(start), text::Bias::Left) == start
                        && document.clip_point_utf16(Unclipped(end), text::Bias::Right) == end,
                    "{}",
                    stale()
                );
                let range = document.anchor_before(start)..document.anchor_after(end);
                Ok(project::Location {
                    buffer: buffer.clone(),
                    range,
                })
            })?
        })
    }

    pub(super) fn export_review(
        &mut self,
        report: Arc<QualityReport>,
        destination: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        cx.spawn(async move |service, cx| {
            let message = ui::t("Choose a new JSON file for the quality summary.");
            ensure!(
                destination.is_absolute()
                    && destination.extension().is_some_and(|ext| ext == "json")
                    && destination
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|name| !name.starts_with('.')),
                "{message}"
            );
            let (roots, batch) = service.update(cx, |this, cx| {
                this.is_review(&report, cx)?;
                let batch = this
                    .review
                    .batch
                    .as_ref()
                    .map(|batch| this.review_input(cx).map(|input| (batch.clone(), input)))
                    .transpose()?;
                let roots = this
                    .project
                    .read(cx)
                    .visible_worktrees(cx)
                    .map(|tree| tree.read(cx).abs_path().to_path_buf())
                    .collect::<Vec<_>>();
                anyhow::Ok((roots, batch))
            })??;
            let source = report.clone();
            let file = destination.clone();
            let temporary = cx
                .background_spawn(async move {
                    let parent = file.parent().context(message)?;
                    ensure!(
                        file.symlink_metadata()
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                            && parent.canonicalize().is_ok_and(|actual| {
                                util::paths::SanitizedPath::new(&actual).as_path() == parent
                            }),
                        "{message}"
                    );
                    if let Some((batch, input)) = batch {
                        batch.validate_all(&input)?;
                    }
                    let bytes = source.summary(&roots)?;
                    let mut temporary = tempfile::NamedTempFile::new_in(parent)
                        .ok()
                        .context(message)?;
                    temporary.write_all(&bytes).ok().context(message)?;
                    temporary.flush().ok().context(message)?;
                    anyhow::Ok(temporary)
                })
                .await?;
            service.read_with(cx, |this, cx| this.is_review(&report, cx))??;
            temporary
                .persist_noclobber(destination)
                .ok()
                .context(message)?;
            Ok(())
        })
    }
}

#[cfg(test)]
pub(super) fn set_fixture(
    service: &mut QualityService,
    report: QualityReport,
    cx: &mut Context<QualityService>,
) {
    service.review.stop();
    service.review.active = true;
    service.review.snapshot = Some(Arc::new(report));
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Entity, TestAppContext};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    async fn idle(
        service: &Entity<QualityService>,
        cx: &mut gpui::VisualTestContext,
    ) -> Result<Arc<QualityReport>> {
        let start = Instant::now();
        loop {
            cx.run_until_parked();
            let (busy, report, status) = service.read_with(cx, |service, cx| {
                (
                    service.review_running(),
                    service.review_snapshot(cx),
                    service.review_status().to_owned(),
                )
            });
            if !busy {
                return report.context(format!("review snapshot: {status}"));
            }
            ensure!(
                start.elapsed() < Duration::from_secs(75),
                "Review timed out"
            );
            let tick = Duration::from_millis(20);
            smol::unblock(move || std::thread::sleep(tick)).await;
            cx.executor().advance_clock(tick);
        }
    }

    #[gpui::test]
    #[ignore = "Requires the verified, network-isolated local SonarLint bundle"]
    async fn offline_workspace_review(cx: &mut TestAppContext) {
        run(cx).await.expect("Java quality integration");
    }

    async fn run(cx: &mut TestAppContext) -> Result<()> {
        use std::fs;
        cx.executor().allow_parking();
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tooling/code_quality/fixtures");
        let file = "src/main/java/sample/QualitySample.java";
        fs::create_dir_all(root.join("src/main/java/sample"))?;
        let original = fs::read(fixtures.join("reports").join(file))?;
        fs::write(root.join(file), &original)?;
        fs::copy(
            fixtures.join("sonar/ReviewCases.java"),
            root.join("src/main/java/sample/ReviewCases.java"),
        )?;
        fs::create_dir(root.join("target"))?;
        let marker = ["sample", "sentinel", "test-value"].join("-");
        fs::write(
            root.join("application.properties"),
            format!("spring.datasource.password={marker}\n"),
        )?;
        for name in [
            "spotbugsXml.xml",
            "pmd.xml",
            "checkstyle-result.xml",
            "dependency-check-report.json",
        ] {
            let dir = if name == "dependency-check-report.json" {
                "dependencies"
            } else {
                "reports"
            };
            fs::write(
                root.join("target").join(name),
                fs::read(fixtures.join(dir).join(name))?,
            )?;
        }
        let observed = Rc::new(Cell::new(None));
        cx.update({
            let observed=observed.clone();
            move |cx|{
                let mut store=settings::SettingsStore::test(cx);
                store.set_user_settings(r#"{"code_quality":{"automatic":false,"rules":{"java:S4973":{"enabled":true},"java:S2245":{"enabled":true}}},"maven":{"auto_import":false,"offline":true}}"#,cx).result().expect("test settings");
                cx.set_global(store);
                theme_settings::init(theme::LoadThemes::JustBase,cx);
                editor::init(cx);
                trusted_worktrees::init(Default::default(),cx);
                crate::code_quality::init(cx);
                cx.observe_new(move |_:&mut QualityService,_,cx|observed.set(Some(cx.entity()))).detach();
            }
        });
        let project = Project::test_with_worktree_trust(
            project::RealFs::new(None, cx.executor()),
            [root.as_path()],
            cx,
        )
        .await;
        let (store, id, trust) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project.worktrees(cx).next().expect("root").read(cx).id(),
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        let selected = PathTrust::Worktree(id);
        trust.update(cx, |trust, cx| {
            trust.trust(&store, [selected.clone()].into_iter().collect(), cx)
        });
        let (_window, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let service = observed.take().context("quality service")?;
        service.update(cx, |service, cx| service.show_review(cx));
        let initial = idle(&service, cx).await?;
        assert_eq!(initial.reports, 0);
        let start = Instant::now();
        service.update(cx, |service, cx| service.scan_review(cx));
        let batch = idle(&service, cx).await?;
        let elapsed = start.elapsed();
        let dispatches = service.read_with(cx, |service, _| service.sequence);
        ensure!(
            batch.reports == 4 && dispatches == 2,
            "reports {}, dispatches {dispatches}",
            batch.reports
        );
        let comparison = batch
            .findings
            .iter()
            .find(|row| row.evidence.iter().any(|e| e.rule == "java:S4973"))
            .context("S4973 not found")?;
        ensure!(
            comparison.evidence.len() == 5,
            "Expected five independent records for the same expression"
        );
        println!("PASS 5 original records from 4 analyzers on one expression");
        ensure!(
            batch.findings.iter().any(|row| {
                row.category == project::java_quality::Category::Security
                    && row.evidence.iter().any(|proof| {
                        proof.rule == "java:S2245"
                            && proof
                                .detail
                                .iter()
                                .any(|detail| detail == "SECURITY_HOTSPOT")
                    })
            }),
            "Lost the original Sonar hotspot kind"
        );
        println!("PASS SECURITY_HOTSPOT retained in searchable evidence");
        let mut tools = BTreeSet::new();
        for row in &batch.findings {
            for proof in &row.evidence {
                tools.insert(proof.tool);
                println!(
                    "Evidence {:?} {} {:?} {} {:?}",
                    proof.tool,
                    proof.rule,
                    proof.version,
                    proof.original_level,
                    row.site.as_ref().map(|site| site.range)
                );
            }
        }
        for tool in [
            Tool::SpotBugs,
            Tool::Pmd,
            Tool::Checkstyle,
            Tool::DependencyCheck,
            Tool::Sonar,
            Tool::Local,
        ] {
            ensure!(tools.contains(&tool), "missing tool {tool:?}");
        }
        ensure!(
            !format!("{batch:?}").contains(&marker),
            "source literal retained"
        );
        let start = Instant::now();
        service.update(cx, |service, cx| service.scan_review(cx));
        let again = idle(&service, cx).await?;
        ensure!(
            again.files == again.reused && again.files >= 2,
            "files not reused"
        );
        assert_eq!(
            service.read_with(cx, |service, _| service.sequence),
            dispatches
        );
        println!(
            "PASS batch {elapsed:?}, unchanged {:?}, {} files reused and no second Sonar dispatch",
            start.elapsed(),
            again.reused
        );
        let output = root.join("summary.json");
        service
            .update(cx, |service, cx| {
                service.export_review(again.clone(), output.clone(), cx)
            })
            .await?;
        let summary = fs::read_to_string(&output)?;
        ensure!(
            !summary.contains(&marker)
                && !summary.contains("message")
                && !summary.contains(root.to_str().context("root")?),
            "private export"
        );
        assert!(
            service
                .update(cx, |service, cx| service.export_review(
                    again.clone(),
                    output.clone(),
                    cx
                ))
                .await
                .is_err()
        );
        cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    panel::update_rule(settings, "pmd:UseEqualsToCompareStrings".into(), false);
                });
            });
        });
        let filtered = idle(&service, cx).await?;
        assert_eq!(filtered.reports, 4);
        let proofs = filtered
            .findings
            .iter()
            .flat_map(|row| row.evidence.iter())
            .map(|e| e.rule.as_str())
            .collect::<BTreeSet<_>>();
        assert!(
            !proofs.contains("pmd:UseEqualsToCompareStrings")
                && proofs.contains("pmd:CompareObjectsWithEquals")
        );
        let replaced = root.join("target/pmd.xml");
        fs::write(replaced, "<pmd/>")?;
        let rejected = root.join("changed.json");
        assert!(
            service
                .update(cx, |service, cx| service.export_review(
                    filtered.clone(),
                    rejected.clone(),
                    cx
                ))
                .await
                .is_err()
        );
        assert!(!rejected.exists());
        println!("PASS rule settings reapplied and replaced report blocked before export");
        service.update(cx, |service, cx| {
            service.scan_review(cx);
            service.cancel_review(cx);
        });
        cx.run_until_parked();
        ensure!(
            !service.read_with(cx, |service, _| service.review_running()),
            "cancelled scan still pending"
        );
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), [selected].into_iter().collect(), cx)
        });
        cx.run_until_parked();
        ensure!(
            service.read_with(cx, |service, cx| service.review_snapshot(cx).is_none()),
            "revoked report"
        );
        assert_eq!(original, fs::read(root.join(file))?);
        println!(
            "PASS no startup scan, summary privacy, no overwrite, cancellation, trust revocation and source preservation"
        );
        Ok(())
    }
}
