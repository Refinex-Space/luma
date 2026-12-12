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
                let (workspace, range, summary, handler) =
                    this.read_with(cx, |service, cx| {
                        let source = buffer.read(cx);
                        ensure!(
                            service.agent_available(&path, cx)
                                && service.config(&path, cx).is_some()
                                && buffer_path(source, cx).as_ref() == Some(&path)
                                && !DisableAiSettings::is_ai_disabled_for_buffer(Some(&buffer), cx),
                            ui::t("Agent unavailable for this file")
                        );
                        let report = service
                            .results
                            .get(&path)
                            .filter(|report| report.stamp == stamp)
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
                        let summary = summary(
                            intent,
                            &service.display_path(&path, cx),
                            issue,
                            report.degraded.as_deref(),
                        );
                        let workspace = service
                            .workspace
                            .upgrade()
                            .context(ui::t("Workspace closed"))?;
                        Ok::<_, anyhow::Error>((
                            workspace,
                            range,
                            summary,
                            cx.global::<AgentDraft>().0,
                        ))
                    })??;
                cx.update(|window, cx| handler(workspace, buffer, range, summary, window, cx))??;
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
