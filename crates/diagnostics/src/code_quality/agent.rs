use super::*;
use anyhow::ensure;
use gpui::Global;
use project::DisableAiSettings;
use std::ops::Range;

type DraftHandler = fn(
    Entity<Workspace>,
    Entity<Buffer>,
    Range<text::Anchor>,
    String,
    &mut Window,
    &mut App,
) -> Result<()>;

struct AgentDraft(DraftHandler);
impl Global for AgentDraft {}

pub fn set_quality_agent(handler: DraftHandler, cx: &mut App) {
    cx.set_global(AgentDraft(handler));
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Recheck {
    Pending,
    Analyzing(u64),
    Stopped,
    Stale,
    Failed,
    NoCoverage,
    Uncertain,
    Present,
    Absent,
}

pub(super) struct TrackedFix {
    pub path: PathBuf,
    pub id: String,
    pub rule: String,
    pub range: [u32; 4],
    pub state: Recheck,
    message: String,
    anchors: Range<text::Anchor>,
    original: ring::digest::Digest,
    entry: Option<project::ProjectEntryId>,
    options: Config,
    watch: Option<Subscription>,
}

impl TrackedFix {
    pub fn watch_buffer(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<QualityService>) {
        // A workspace scan can target a buffer retained by the Agent without an editor tab.
        let path = self.path.clone();
        self.watch = Some(
            cx.subscribe(buffer, move |service, _, event: &BufferEvent, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::Reloaded
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::Saved
                ) && !service.tracked.values().any(|(open, _)| open == &path)
                {
                    service.invalidate(&path, cx);
                }
            }),
        );
    }

    pub fn compare(&self, report: &FileResult, buffer: &Buffer, options: &Config) -> Recheck {
        if buffer.has_conflict()
            || self.entry.is_none()
            || project::File::from_dyn(buffer.file()).and_then(project::File::project_entry_id)
                != self.entry
        {
            return Recheck::Stale;
        }
        if self.options.rules != options.rules {
            return Recheck::NoCoverage;
        }
        let Some(digest) = &report.digest else {
            return Recheck::NoCoverage;
        };
        let snapshot = buffer.as_text_snapshot();
        let unchanged = digest.as_ref() == self.original.as_ref();
        let anchored = self.anchors.start.is_valid(snapshot) && self.anchors.end.is_valid(snapshot);
        let mut uncertain = false;
        for issue in report.issues.iter().filter(|issue| issue.rule == self.rule) {
            let same_range = unchanged && issue.range == self.range
                || anchored
                    && fixes::offsets(snapshot, issue.range).is_some_and(|range| {
                        range.start == snapshot.offset_for_anchor(&self.anchors.start)
                            && range.end == snapshot.offset_for_anchor(&self.anchors.end)
                    });
            if same_range && issue.message == self.message {
                return Recheck::Present;
            }
            // The analyzer has no persistent finding IDs. A moved or rewritten
            // occurrence of the same rule cannot prove that this fix worked.
            uncertain = true;
        }
        if report.degraded.is_some() {
            Recheck::NoCoverage
        } else if uncertain || unchanged {
            Recheck::Uncertain
        } else {
            Recheck::Absent
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub(super) enum Intent {
    Add,
    Explain,
    Fix,
}

impl Intent {
    pub fn id(self) -> &'static str {
        match self {
            Self::Add => "Add to Agent",
            Self::Explain => "Explain with Agent",
            Self::Fix => "Ask Agent to Fix",
        }
    }

    pub fn label(self) -> &'static str {
        ui::t(self.id())
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Add => "",
            Self::Explain => {
                "Explain why this issue was reported and whether it applies here. Do not edit files.\n"
            }
            Self::Fix => {
                "Propose a minimal fix for this issue. Check the surrounding logic, preserve intended behavior and suggest a focused test.\n"
            }
        }
    }
}

fn summary(intent: Intent, path: &str, issue: &Issue, degraded: Option<&str>) -> String {
    use std::fmt::Write as _;
    let [line, col, end_line, end_col] = issue.range;
    let mut text = format!(
        "{}Luma Code Quality · {} · {} · {}\n{}:{}:{}–{}:{}\n{}",
        intent.instruction(),
        issue.rule,
        issue.severity,
        issue.kind,
        path.replace(char::is_control, " "),
        line + 1,
        col + 1,
        end_line + 1,
        end_col + 1,
        issue.message
    );
    for item in issue.related.iter().take(4) {
        write!(
            &mut text,
            "\nRelated {}:{} · {}",
            item.range[0] + 1,
            item.range[1] + 1,
            item.message
        )
        .log_err();
    }
    if let Some(reason) = degraded {
        write!(&mut text, "\nAnalysis limitation: {reason}").log_err();
    }
    text.push('\n');
    text
}

impl QualityService {
    pub(super) fn recheck_fix(&mut self, cx: &mut Context<Self>) {
        if let Some(reason) = self.blocked(cx) {
            self.status = reason.into();
        } else if let Some(fix) = &mut self.tracked_fix {
            fix.state = Recheck::Analyzing(self.sequence + 1);
            let path = fix.path.clone();
            self.enqueue(vec![path], 1, true, cx);
        } else {
            self.status = ui::t("No tracked fix").into();
        }
        cx.notify();
    }

    pub(super) fn agent_available(&self, path: &Path, cx: &App) -> bool {
        if !cx.has_global::<AgentDraft>() || self.blocked(cx).is_some() {
            return false;
        }
        let Some(location) = self
            .project
            .read(cx)
            .project_path_for_absolute_path(path, cx)
        else {
            return false;
        };
        !DisableAiSettings::get(
            Some(SettingsLocation {
                worktree_id: location.worktree_id,
                path: &location.path,
            }),
            cx,
        )
        .disable_ai
    }

    pub(super) fn draft(
        &mut self,
        path: PathBuf,
        stamp: u64,
        index: usize,
        intent: Intent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.agent_available(&path, cx) {
            self.status = ui::t("Agent unavailable for this file").into();
            cx.notify();
            return;
        }
        let Some((location, _, _)) = self.config(&path, cx) else {
            return;
        };
        let open = self
            .project
            .update(cx, |project, cx| project.open_buffer(location, cx));
        cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let buffer = open.await.context(ui::t("Cannot load the issue file"))?;
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                let version = snapshot.version().clone();
                let digest = cx
                    .background_spawn(async move {
                        ring::digest::digest(&ring::digest::SHA256, snapshot.text().as_bytes())
                    })
                    .await;
                let (workspace, range, summary, handler, fix) =
                    this.read_with(cx, |service, cx| {
                        let source = buffer.read(cx);
                        let (_, _, options) = service
                            .config(&path, cx)
                            .context(ui::t("Agent unavailable for this file"))?;
                        ensure!(
                            service.agent_available(&path, cx)
                                && buffer_path(source, cx).as_ref() == Some(&path)
                                && !DisableAiSettings::is_ai_disabled_for_buffer(Some(&buffer), cx),
                            ui::t("Agent unavailable for this file")
                        );
                        let report = service
                            .results
                            .get(&path)
                            .filter(|report| {
                                report.stamp == stamp && report.source_current(service, &path, cx)
                            })
                            .context(ui::t("Issue changed. Analyze the file again"))?;
                        // A workspace scan can release a closed buffer. Reopening it assigns a new ID.
                        ensure!(
                            source.as_text_snapshot().version() == &version
                                && report
                                    .digest
                                    .as_ref()
                                    .is_some_and(|hash| hash.as_ref() == digest.as_ref())
                                && (report.matches(&buffer, cx)
                                    || !report.unsaved
                                        && report
                                            .buffer
                                            .as_ref()
                                            .is_some_and(|(id, _)| *id != buffer.entity_id())),
                            ui::t("File changed. Analyze it again before attaching")
                        );
                        let issue = report
                            .issues
                            .get(index)
                            .context(ui::t("Issue is no longer available"))?;
                        let snapshot = source.as_text_snapshot();
                        let exact = super::fixes::offsets(snapshot, issue.range)
                            .context(ui::t("Invalid issue location"))?;
                        let fix = (intent == Intent::Fix).then(|| TrackedFix {
                            path: path.clone(),
                            id: format!("Q-{stamp}-{}", index + 1),
                            rule: issue.rule.clone(),
                            range: issue.range,
                            state: Recheck::Pending,
                            message: issue.message.clone(),
                            anchors: snapshot.anchor_after(exact.start)
                                ..snapshot.anchor_before(exact.end),
                            original: digest,
                            entry: project::File::from_dyn(source.file())
                                .and_then(project::File::project_entry_id),
                            options,
                            watch: None,
                        });
                        let start = snapshot.offset_to_point(exact.start);
                        let end = snapshot.offset_to_point(exact.end);
                        let first = snapshot.point_to_offset(text::Point::new(start.row, 0));
                        let last = snapshot
                            .point_to_offset(text::Point::new(end.row, snapshot.line_len(end.row)));
                        let region = if last - first <= 4096 && end.row - start.row < 12 {
                            first..last
                        } else {
                            exact
                        };
                        ensure!(
                            !region.is_empty() && region.len() <= 4096,
                            ui::t("Issue is too large or has no attachable code")
                        );
                        let range =
                            snapshot.anchor_before(region.start)..snapshot.anchor_after(region.end);
                        let mut summary = summary(
                            intent,
                            &service.display_path(&path, cx),
                            issue,
                            report.degraded.as_deref(),
                        );
                        if let Some(fix) = &fix {
                            summary.push_str(&format!("Luma Code Quality · {}\n", fix.id));
                        }
                        let workspace = service
                            .workspace
                            .upgrade()
                            .context(ui::t("Workspace closed"))?;
                        Ok::<_, anyhow::Error>((
                            workspace,
                            range,
                            summary,
                            cx.global::<AgentDraft>().0,
                            fix,
                        ))
                    })??;
                cx.update(|window, cx| {
                    handler(workspace, buffer.clone(), range, summary, window, cx)
                })??;
                if let Some(mut fix) = fix {
                    this.update(cx, |service, cx| {
                        fix.watch_buffer(&buffer, cx);
                        service.tracked_fix = Some(fix);
                        cx.notify();
                    })?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = outcome {
                this.update(cx, |service, cx| {
                    service.status = error.to_string();
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
    }
}
