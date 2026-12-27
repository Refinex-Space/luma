use super::*;
use anyhow::{Result, ensure};
use git::repository::{BranchSyncError, ConfirmedPush, REMOTE_CANCELLED_BY_USER};
use project::git_store::RepositoryState;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum CommitAction {
    Local,
    Push,
}

#[derive(Clone)]
pub(super) struct PendingPush {
    repository: Entity<Repository>,
    branch: Branch,
}

fn push_context_changed() -> &'static str {
    ui::t("The repository, branch or remote changed. Push cancelled.")
}

fn confirmed_push_error(error: anyhow::Error) -> anyhow::Error {
    // Git diagnostics may include the configured endpoint or credentials.
    let reason = error.to_string();
    let message = if error.is::<BranchSyncError>() {
        push_context_changed()
    } else if reason == REMOTE_CANCELLED_BY_USER {
        REMOTE_CANCELLED_BY_USER
    } else if reason.contains("[rejected]")
        || reason.contains("non-fast-forward")
        || reason.contains("[remote rejected]")
    {
        ui::t("Push rejected: fetch and integrate remote changes before pushing again")
    } else if reason.contains("Authentication failed") || reason.contains("Permission denied") {
        ui::t("Authentication Failed")
    } else {
        ui::t("Git operation failed. Check the branch, remote and access permissions.")
    };
    anyhow::anyhow!(message)
}

impl PendingPush {
    pub(super) fn for_commit(panel: &GitPanel, cx: &App) -> Result<Self> {
        let push = Self::capture(panel, cx)?;
        ensure!(
            panel.project.read(cx).is_local(),
            ui::t("Commit and Push requires a local repository")
        );
        Ok(push)
    }

    pub(super) fn capture(panel: &GitPanel, cx: &App) -> Result<Self> {
        ensure!(
            panel.pending_remote_operation.is_none(),
            ui::t("Git operation in progress")
        );
        let repository = panel
            .active_repository
            .clone()
            .context(ui::t("No active repository"))?;
        let branch = repository
            .read(cx)
            .branch
            .clone()
            .context(ui::t("No active branch"))?;
        let push = Self { repository, branch };
        push.validate(panel, cx)?;
        Ok(push)
    }

    // A commit changes the tip and ahead count, but must never change the
    // identity of either end of the push.
    fn same_branch(&self, branch: &Branch) -> bool {
        branch.is_head
            && branch.ref_name.starts_with("refs/heads/")
            && self.branch.ref_name == branch.ref_name
            && self
                .branch
                .upstream
                .as_ref()
                .map(|upstream| &upstream.ref_name)
                == branch.upstream.as_ref().map(|upstream| &upstream.ref_name)
    }

    pub(super) fn validate(&self, panel: &GitPanel, cx: &App) -> Result<()> {
        ensure!(
            panel.can_push_and_pull(cx),
            ui::t("Push is unavailable in a shared session")
        );
        ensure!(
            panel.has_write_access(cx)
                && !matches!(panel.git_access, Some(Ok(GitAccess::No) | Err(_))),
            ui::t("Repository access denied")
        );
        ensure!(
            panel.active_repository.as_ref() == Some(&self.repository)
                && panel.project.read(cx).active_repository(cx).as_ref() == Some(&self.repository)
                && self
                    .repository
                    .read(cx)
                    .branch
                    .as_ref()
                    .is_some_and(|branch| self.same_branch(branch)),
            push_context_changed()
        );
        Ok(())
    }

    pub(super) fn start(
        self,
        panel: &mut GitPanel,
        window: &mut Window,
        cx: &mut Context<GitPanel>,
    ) {
        if let Err(error) = self.validate(panel, cx) {
            panel.show_error_toast("push", error, cx);
            return;
        }
        if !panel.start_remote_operation(RemoteOperationKind::Push, cx) {
            panel.show_error_toast(
                "push",
                anyhow::anyhow!(ui::t("Git operation in progress")),
                cx,
            );
            return;
        }
        let head = self
            .repository
            .update(cx, |repository, _| repository.head_sha());
        cx.spawn_in(window, async move |panel, cx| {
            let _clear_pending_remote_operation =
                cx.on_drop(&panel, GitPanel::clear_remote_operation);
            let result = async {
                let head = head.await??.context(push_context_changed())?;
                self.confirm_and_push(&head, &panel, cx).await
            }
            .await;
            if let Err(error) = result {
                panel
                    .update(cx, |panel, cx| panel.show_error_toast("push", error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    async fn confirm_and_push(
        self,
        head: &str,
        panel: &WeakEntity<GitPanel>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let mut remotes = self
            .repository
            .update(cx, |repo, _| repo.get_remotes(None, true))
            .await?
            .map_err(|_| anyhow::anyhow!(ui::t("No remote configured for repository")))?;
        ensure!(
            !remotes.is_empty(),
            ui::t("No remote configured for repository")
        );
        remotes.sort_by(|left, right| left.name.cmp(&right.name));
        let choice = panel.update_in(cx, |panel, window, cx| {
            self.validate(panel, cx)?;
            anyhow::Ok(picker_prompt::prompt(
                ui::t("Pick which remote to push to"),
                remotes.iter().map(|remote| remote.name.clone()).collect(),
                panel.workspace.clone(),
                window,
                cx,
            ))
        })??;
        let Some(index) = choice.await else {
            return Ok(());
        };
        let remote = remotes.get(index).context(push_context_changed())?.clone();
        ensure!(
            remote.is_valid_push_name(),
            ui::t("Invalid or ambiguous remote branch")
        );

        let destination = self.repository.update(cx, |repo, _| {
            let remote = remote.clone();
            repo.send_job("push_destination", None, move |state, _| async move {
                let RepositoryState::Local(local) = state else {
                    anyhow::bail!(ui::t("Commit and Push requires a local repository"));
                };
                local.backend.push_destination(remote, local.environment).await
                    .map_err(|_| anyhow::anyhow!(ui::t("Cannot verify a single push destination. Check the remote configuration.")))
            })
        }).await??;
        let remote_branch = self
            .branch
            .upstream
            .as_ref()
            .and_then(|upstream| upstream.ref_name.strip_prefix("refs/remotes/"))
            .and_then(|reference| reference.strip_prefix(remote.name.as_str()))
            .and_then(|reference| reference.strip_prefix('/'))
            .unwrap_or_else(|| self.branch.name());
        let confirmed = panel.update_in(cx, |panel, window, cx| {
            self.validate(panel, cx)?;
            let repository = repository_display_name(Some(&self.repository), &panel.project, cx);
            let mut detail = format!(
                "{} · {} ({}) → {}",
                MarkdownInlineCode(&repository),
                MarkdownInlineCode(self.branch.name()),
                MarkdownInlineCode(util::truncate(head, 8)),
                MarkdownInlineCode(&format!("{}/{remote_branch}", remote.name)),
            );
            if self
                .branch
                .upstream
                .as_ref()
                .is_none_or(|upstream| upstream.tracking == UpstreamTracking::Gone)
            {
                detail.push_str("\n\n");
                detail.push_str(ui::t(
                    "This push will not set an upstream. Use Publish to set one.",
                ));
            }
            anyhow::Ok(window.prompt(
                PromptLevel::Info,
                ui::t("Push all outgoing commits?"),
                Some(&detail),
                &[
                    gpui::PromptButton::new(ui::t("Push")),
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                ],
                cx,
            ))
        })??;
        if confirmed.await? != 0 {
            return Ok(());
        }
        let target = ConfirmedPush {
            branch: self.branch.clone(),
            commit: head.to_owned().into(),
            remote: remote.clone(),
            remote_ref: format!("refs/heads/{remote_branch}").into(),
            destination,
        };

        // Validate on the repository's job queue as the file watcher may not
        // have delivered a checkout, reset or config change yet.
        let request = panel.update_in(cx, |panel, window, cx| {
            self.validate(panel, cx)?;
            let askpass = panel.askpass_delegate(format!("git push {}", remote.name), window, cx);
            let panel = cx.weak_entity();
            let pending = self.clone();
            anyhow::Ok(self.repository.update(cx, |repo, _| {
                repo.send_job("push", None, move |state, cx| async move {
                    let RepositoryState::Local(local) = state else {
                        anyhow::bail!(ui::t("Commit and Push requires a local repository"));
                    };
                    ensure!(
                        matches!(local.backend.check_access().await, Ok(GitAccess::Yes)),
                        ui::t("Repository access denied")
                    );
                    let branches = local
                        .backend
                        .branches()
                        .await
                        .map_err(|_| anyhow::anyhow!(push_context_changed()))?;
                    ensure!(
                        branches.error.is_none()
                            && branches
                                .branches
                                .iter()
                                .any(|branch| pending.same_branch(branch))
                            && local.backend.head_sha().await.as_deref()
                                == Some(target.commit.as_str()),
                        push_context_changed()
                    );
                    panel.read_with(&cx, |panel, cx| pending.validate(panel, cx))??;
                    telemetry::event!("Git Pushed");
                    local
                        .backend
                        .push_confirmed_commit(target, askpass, local.environment, cx)
                        .await
                        .map_err(confirmed_push_error)
                })
            }))
        })??;
        let output = request.await??;
        self.repository.update(cx, Repository::refresh_status);
        let action = RemoteAction::Push(self.branch.name().to_owned().into(), remote);
        panel.update(cx, |panel, cx| panel.show_remote_output(action, output, cx))?;
        Ok(())
    }

    pub(super) async fn push_direct(
        self,
        remote: Remote,
        force_push: bool,
        panel: &WeakEntity<GitPanel>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        ensure!(
            remote.is_valid_push_name(),
            ui::t("Invalid or ambiguous remote branch")
        );
        let upstream = self
            .branch
            .upstream
            .as_ref()
            .filter(|upstream| matches!(upstream.tracking, UpstreamTracking::Tracked(_)));
        let options = if force_push {
            Some(PushOptions::Force)
        } else {
            upstream.is_none().then_some(PushOptions::SetUpstream)
        };
        let destination = upstream
            .and_then(Upstream::branch_name)
            .unwrap_or_else(|| self.branch.name());
        let destination = destination.to_owned().into();
        let push = panel.update_in(cx, |panel, window, cx| {
            self.validate(panel, cx)?;
            let askpass = panel.askpass_delegate(format!("git push {}", remote.name), window, cx);
            telemetry::event!("Git Pushed");
            anyhow::Ok(self.repository.update(cx, |repo, cx| {
                repo.push(
                    self.branch.name().to_owned().into(),
                    destination,
                    remote.name.clone(),
                    options,
                    askpass,
                    cx,
                )
            }))
        })??;
        let output = push.await??;
        let action = RemoteAction::Push(self.branch.name().to_owned().into(), remote);
        panel.update(cx, |panel, cx| panel.show_remote_output(action, output, cx))?;
        Ok(())
    }
}

const MESSAGE_HISTORY_LIMIT: usize = 10;

#[derive(Clone)]
pub(super) struct RecentMessages {
    repository: Entity<Repository>,
    head: SharedString,
}

impl RecentMessages {
    pub(super) fn capture(panel: &GitPanel, cx: &App) -> Option<Self> {
        let repository = panel.active_repository.clone()?;
        let head = repository.read(cx).head_commit.as_ref()?.sha.clone();
        Some(Self { repository, head })
    }

    fn can_replace(&self, panel: &GitPanel, cx: &App) -> bool {
        panel.active_repository.as_ref() == Some(&self.repository)
            && panel.project.read(cx).active_repository(cx).as_ref() == Some(&self.repository)
            && self
                .repository
                .read(cx)
                .head_commit
                .as_ref()
                .is_some_and(|commit| commit.sha == self.head)
            && panel.commit_editor_repository == Some(self.repository.entity_id())
            && panel.has_write_access(cx)
            && panel.pending_amend_load.is_none()
            && panel.pending_commit.is_none()
            && !panel.is_generating_commit_message()
    }

    pub(super) fn replace(
        &self,
        panel: &GitPanel,
        message: SharedString,
        window: &mut Window,
        cx: &mut Context<GitPanel>,
    ) {
        if !self.can_replace(panel, cx) || message.trim().is_empty() {
            return;
        }
        let buffer = panel.commit_message_buffer(cx);
        let version = buffer.read(cx).version();
        let draft = buffer.read(cx).text();
        let confirm = (!draft.is_empty() && draft != message.as_str()).then(|| {
            window.prompt(
                PromptLevel::Warning,
                ui::t("Replace the current draft?"),
                None,
                &[
                    gpui::PromptButton::new(ui::t("Replace")),
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                ],
                cx,
            )
        });
        let history = self.clone();
        cx.spawn_in(window, async move |panel, cx| {
            if let Some(confirm) = confirm
                && !matches!(confirm.await, Ok(0))
            {
                return;
            }
            panel
                .update_in(cx, |panel, window, cx| {
                    if history.can_replace(panel, cx)
                        && panel.commit_message_buffer(cx) == buffer
                        && buffer.read(cx).version() == version
                    {
                        panel.focus_editor(&FocusEditor, window, cx);
                        panel
                            .commit_editor
                            .update(cx, |editor, cx| editor.set_text(message, window, cx));
                    }
                })
                .log_err();
        })
        .detach();
    }

    fn entry(&self, commit: CommitDetails, panel: WeakEntity<GitPanel>) -> ContextMenuEntry {
        let history = self.clone();
        let summary = commit.message.trim().lines().next().unwrap_or_default();
        ContextMenuEntry::new(format!(
            "{}   {}",
            util::truncate(&commit.sha, 8),
            util::truncate_and_trailoff(summary, 58)
        ))
        .disabled(summary.is_empty())
        .handler(move |window, cx| {
            panel
                .update(cx, |panel, cx| {
                    history.replace(panel, commit.message.clone(), window, cx)
                })
                .log_err();
        })
    }

    pub(super) fn menu(
        self,
        panel: WeakEntity<GitPanel>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let head = self.repository.read(cx).head_commit.as_ref()?.clone();
        if head.sha != self.head {
            return None;
        }
        let source = GitPanel::commit_history_log_source(&self.repository, cx);
        let graph = source.and_then(|source| {
            self.repository
                .read(cx)
                .get_graph_data(source, LogOrder::DateOrder)
        });
        // Read only enough data for the menu. The full graph may not be ready,
        // particularly on an SSH connection where history isn't preloaded.
        let revisions = if let Some(graph) = graph.filter(|graph| {
            graph
                .commit_data
                .first()
                .is_some_and(|commit| commit.sha.to_string() == self.head.as_str())
        }) {
            graph
                .commit_data
                .iter()
                .skip(1)
                .take(MESSAGE_HISTORY_LIMIT - 1)
                .map(|commit| commit.sha.to_string())
                .collect::<Vec<_>>()
        } else {
            (1..MESSAGE_HISTORY_LIMIT)
                .map(|index| format!("{}~{index}", self.head))
                .collect()
        };
        Some(ContextMenu::build(window, cx, |menu, _, cx| {
            let menu = menu
                .header(ui::t("Recent Commit Messages"))
                .item(self.entry(head, panel.clone()));
            cx.spawn(async move |menu, cx| {
                for revision in revisions {
                    if menu.upgrade().is_none() {
                        break;
                    }
                    let details = self
                        .repository
                        .read_with(cx, |repository, cx| repository.show_commit(revision, cx));
                    let Ok(commit) = details.await else {
                        // First-parent traversal ends at the root or a shallow boundary.
                        break;
                    };
                    if menu
                        .update(cx, |menu, cx| {
                            menu.push_item(self.entry(commit, panel.clone()));
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            menu
        }))
    }
}
